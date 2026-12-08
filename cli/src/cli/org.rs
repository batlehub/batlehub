//! `org` (RFC 0015-bis §4.4, §4.5's CLI mocks): organisations, their members
//! and the namespaces they own.

use anyhow::Result;
use clap::Subcommand;
use serde_json::{json, Value};

use crate::api::BatleHubClient;
use crate::confirm::confirm;
use crate::render::{ctx, data, show};

#[derive(Subcommand)]
pub enum OrgCmd {
    /// The organisations you can see; `--all` for every one, the ownerless worklist included [admin]
    List {
        #[arg(long)]
        all: bool,
        /// Page of 100, from 0 (not with `--all`)
        #[arg(long, default_value_t = 0, conflicts_with = "all")]
        page: u64,
    },
    /// Create an organisation; you become its first owner (`orgs:create`)
    Create {
        slug: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// An organisation's page: namespaces, members, packages, default visibility
    Show { slug: String },
    /// Change name, description or default visibility [owner]
    Edit {
        slug: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// public, internal, team (Organisation), private, or `none` to clear
        #[arg(long)]
        default_visibility: Option<String>,
        /// A new slug, for a migrated organisation with no owner, once [admin]
        #[arg(long)]
        rename: Option<String>,
    },
    /// Delete an organisation with no namespace attached [owner]
    Delete { slug: String },
    /// Members and their roles
    Member {
        #[command(subcommand)]
        cmd: OrgMemberCmd,
    },
    /// The namespaces an organisation owns
    Namespace {
        #[command(subcommand)]
        cmd: OrgNamespaceCmd,
    },
    /// The packages under an organisation's namespaces that you can see
    Packages {
        slug: String,
        #[arg(long)]
        registry: Option<String>,
        /// Page of 100, from 0
        #[arg(long, default_value_t = 0)]
        page: u64,
    },
    /// Remove the package owner rows left under the organisation's prefixes [owner]
    Handover { slug: String },
}

#[derive(Subcommand)]
pub enum OrgMemberCmd {
    /// The members [member]
    List { slug: String },
    /// Add a member, or change its role [owner]
    Add {
        slug: String,
        /// `user:<provider>:<id>` or `group:<provider>:<name>`
        subject: String,
        /// owner, maintainer or member
        #[arg(long, default_value = "member")]
        role: String,
    },
    /// Remove a member; any member may remove itself [owner]
    Remove { slug: String, subject: String },
}

#[derive(Subcommand)]
pub enum OrgNamespaceCmd {
    /// The namespaces the organisation owns
    List { slug: String },
    /// Attach a prefix on a local or hybrid registry [owner, `namespaces:claim`]
    Attach {
        slug: String,
        registry: String,
        prefix: String,
    },
    /// Detach a prefix; an administrator's once packages lie under it [owner]
    Detach {
        slug: String,
        registry: String,
        prefix: String,
    },
}

fn done(message: &str) {
    if !ctx().structured() {
        eprintln!("{message}");
    }
}

/// `team` is labelled *Organisation* (§15 decision 16).
fn visibility_label(v: &Value) -> String {
    match v.as_str() {
        Some("team") => "org".to_owned(),
        Some(s) => s.to_owned(),
        None => "—".to_owned(),
    }
}

/// `4 (2 owners, 2 maintainers)`, zero roles left out.
fn members_line(c: &Value) -> Option<String> {
    let n = |k: &str| c[k].as_u64().unwrap_or(0);
    let parts: Vec<String> = [
        ("owners", "owner"),
        ("maintainers", "maintainer"),
        ("members", "member"),
    ]
    .iter()
    .filter(|(k, _)| n(k) > 0)
    .map(|(k, one)| format!("{} {}", n(k), if n(k) == 1 { one } else { k }))
    .collect();
    c.is_object().then(|| {
        let total = n("owners") + n("maintainers") + n("members");
        format!("{total} ({})", parts.join(", "))
    })
}

fn print_page(v: &Value) {
    println!(
        "{} ({})",
        v["name"].as_str().unwrap_or_default(),
        v["slug"].as_str().unwrap_or_default()
    );
    if let Some(d) = v["description"].as_str().filter(|d| !d.is_empty()) {
        println!("{d}");
    }
    println!();
    let namespaces: Vec<String> = v["namespaces"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|n| {
            format!(
                "{}/{}",
                n["registry"].as_str().unwrap_or_default(),
                n["prefix"].as_str().unwrap_or_default()
            )
        })
        .collect();
    println!(
        "NAMESPACES  {}",
        if namespaces.is_empty() {
            "—".to_owned()
        } else {
            namespaces.join("  ")
        }
    );
    if let Some(m) = members_line(&v["member_counts"]) {
        println!("MEMBERS     {m}");
    }
    println!("PACKAGES    {}", v["package_count"].as_u64().unwrap_or(0));
    println!("DEFAULT     {}", visibility_label(&v["default_visibility"]));
}

/// "page N, M of TOTAL" when a page of `{ items, total, page, per_page }`
/// leaves rows after it.
fn more_pages_hint(v: &Value) -> Option<String> {
    let n = |k: &str| v[k].as_u64().unwrap_or(0);
    let shown = v["items"].as_array().map_or(0, Vec::len) as u64;
    let seen = n("page") * n("per_page") + shown;
    (seen < n("total")).then(|| {
        format!(
            "page {}, {shown} of {}; next: --page {}",
            n("page"),
            n("total"),
            n("page") + 1
        )
    })
}

const ORG_COLUMNS: &[&str] = &["slug", "name", "role", "owners"];

/// The PATCH body of `org edit`: only the fields given. `none` clears the
/// default visibility and `org` is the API's `team`.
fn edit_body(
    name: Option<String>,
    description: Option<String>,
    default_visibility: Option<String>,
    rename: Option<String>,
) -> Value {
    let mut body = serde_json::Map::new();
    if let Some(n) = name {
        body.insert("name".into(), json!(n));
    }
    if let Some(d) = description {
        body.insert("description".into(), json!(d));
    }
    if let Some(v) = default_visibility {
        let v = match v.as_str() {
            "none" => Value::Null,
            "org" => json!("team"),
            _ => json!(v),
        };
        body.insert("default_visibility".into(), v);
    }
    if let Some(r) = rename {
        body.insert("slug".into(), json!(r));
    }
    Value::Object(body)
}

pub async fn run(cmd: OrgCmd, client: &BatleHubClient) -> Result<()> {
    match cmd {
        OrgCmd::List { all, page } => {
            let v = client.org_list(all, page).await?;
            show(&v, if all { &v } else { &v["items"] }, ORG_COLUMNS)
        }
        OrgCmd::Create {
            slug,
            name,
            description,
        } => {
            let v = client
                .org_create(&json!({
                    "slug": slug,
                    "name": name,
                    "description": description.unwrap_or_default(),
                }))
                .await?;
            if ctx().structured() {
                return data(&v);
            }
            done(&format!("created organisation {slug}; you are its owner"));
            Ok(())
        }
        OrgCmd::Show { slug } => {
            let v = client.org_show(&slug).await?;
            if ctx().structured() {
                return data(&v);
            }
            print_page(&v);
            Ok(())
        }
        OrgCmd::Edit {
            slug,
            name,
            description,
            default_visibility,
            rename,
        } => {
            let body = edit_body(name, description, default_visibility, rename);
            let v = client.org_edit(&slug, &body).await?;
            if ctx().structured() {
                return data(&v);
            }
            print_page(&v);
            Ok(())
        }
        OrgCmd::Delete { slug } => {
            confirm("delete", &[format!("organisation {slug}")], None)?;
            client.org_delete(&slug).await?;
            done(&format!(
                "deleted organisation {slug}; its slug is never reused"
            ));
            Ok(())
        }
        OrgCmd::Member { cmd } => match cmd {
            OrgMemberCmd::List { slug } => {
                let v = client.org_members(&slug).await?;
                show(&v, &v, &["subject", "kind", "role"])
            }
            OrgMemberCmd::Add {
                slug,
                subject,
                role,
            } => {
                client.org_member_set(&slug, &subject, &role).await?;
                done(&format!("{subject} is a {role} of {slug}"));
                Ok(())
            }
            OrgMemberCmd::Remove { slug, subject } => {
                client.org_member_remove(&slug, &subject).await?;
                done(&format!("removed {subject} from {slug}"));
                Ok(())
            }
        },
        OrgCmd::Namespace { cmd } => match cmd {
            OrgNamespaceCmd::List { slug } => {
                let v = client.org_namespaces(&slug).await?;
                show(&v, &v, &["registry", "prefix"])
            }
            OrgNamespaceCmd::Attach {
                slug,
                registry,
                prefix,
            } => {
                let v = client.org_attach(&slug, &registry, &prefix).await?;
                if ctx().structured() {
                    return data(&v);
                }
                done(&format!("attached {registry}/{prefix} to {slug}"));
                Ok(())
            }
            OrgNamespaceCmd::Detach {
                slug,
                registry,
                prefix,
            } => {
                client.org_detach(&slug, &registry, &prefix).await?;
                done(&format!("detached {registry}/{prefix} from {slug}"));
                Ok(())
            }
        },
        OrgCmd::Packages {
            slug,
            registry,
            page,
        } => {
            let v = client
                .org_packages(&slug, registry.as_deref(), page)
                .await?;
            show(
                &v,
                &v["items"],
                &["name", "registry", "latest", "visibility", "updated"],
            )?;
            // On stderr, so a piped table keeps only its rows.
            if let Some(hint) = more_pages_hint(&v).filter(|_| !ctx().structured()) {
                eprintln!("{hint}");
            }
            Ok(())
        }
        OrgCmd::Handover { slug } => {
            let v = client.org_handover(&slug).await?;
            if ctx().structured() {
                return data(&v);
            }
            done(&format!(
                "handed {} packages to {slug}",
                v["count"].as_u64().unwrap_or(0)
            ));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_line_reads_like_the_mock() {
        let c = json!({"owners": 2, "maintainers": 2, "members": 0});
        assert_eq!(
            members_line(&c).as_deref(),
            Some("4 (2 owners, 2 maintainers)")
        );
        let one = json!({"owners": 1, "maintainers": 0, "members": 0});
        assert_eq!(members_line(&one).as_deref(), Some("1 (1 owner)"));
        assert_eq!(members_line(&Value::Null), None);
    }
}
