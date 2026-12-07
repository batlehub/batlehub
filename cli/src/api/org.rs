//! `/api/v1/orgs*` (RFC 0015-bis §4.4). Answers are the server's JSON, as in
//! [`super::journeys`]: the OpenAPI spec is the contract.

use anyhow::Result;
use reqwest::Method;
use serde_json::{json, Value};

use super::auth::percent_encode as enc;
use super::{expect_ok, BatleHubClient};

fn org(slug: &str) -> String {
    format!("/api/v1/orgs/{}", enc(slug))
}

impl BatleHubClient {
    /// `--all` is the admin worklist, an array; otherwise one page of
    /// `{ items, total, page, per_page }`.
    pub async fn org_list(&self, all: bool, page: u64) -> Result<Value> {
        if all {
            return self.get("/api/v1/admin/orgs").await;
        }
        let q = [("page", page.to_string()), ("per_page", "100".to_owned())];
        self.get_with_params("/api/v1/orgs", &q).await
    }

    pub async fn org_create(&self, body: &Value) -> Result<Value> {
        self.post("/api/v1/orgs", body).await
    }

    pub async fn org_show(&self, slug: &str) -> Result<Value> {
        self.get(&org(slug)).await
    }

    pub async fn org_edit(&self, slug: &str, body: &Value) -> Result<Value> {
        let req = self.request(Method::PATCH, &org(slug)).json(body);
        expect_ok(self.send(req).await?).await
    }

    pub async fn org_delete(&self, slug: &str) -> Result<()> {
        self.delete(&org(slug)).await
    }

    pub async fn org_members(&self, slug: &str) -> Result<Value> {
        self.get(&format!("{}/members", org(slug))).await
    }

    pub async fn org_member_set(&self, slug: &str, subject: &str, role: &str) -> Result<()> {
        self.put(
            &format!("{}/members/{}", org(slug), enc(subject)),
            &json!({ "role": role }),
        )
        .await
    }

    pub async fn org_member_remove(&self, slug: &str, subject: &str) -> Result<()> {
        self.delete(&format!("{}/members/{}", org(slug), enc(subject)))
            .await
    }

    pub async fn org_namespaces(&self, slug: &str) -> Result<Value> {
        self.get(&format!("{}/namespaces", org(slug))).await
    }

    pub async fn org_attach(&self, slug: &str, registry: &str, prefix: &str) -> Result<Value> {
        self.post(
            &format!("{}/namespaces", org(slug)),
            &json!({ "registry": registry, "prefix": prefix }),
        )
        .await
    }

    pub async fn org_detach(&self, slug: &str, registry: &str, prefix: &str) -> Result<()> {
        // The route takes the prefix's own `/`s as segments.
        let prefix: Vec<String> = prefix.split('/').map(enc).collect();
        self.delete(&format!(
            "{}/namespaces/{}/{}",
            org(slug),
            enc(registry),
            prefix.join("/")
        ))
        .await
    }

    pub async fn org_packages(
        &self,
        slug: &str,
        registry: Option<&str>,
        page: u64,
    ) -> Result<Value> {
        let mut q = vec![("page", page.to_string()), ("per_page", "100".to_owned())];
        if let Some(r) = registry {
            q.push(("registry", r.to_owned()));
        }
        self.get_with_params(&format!("{}/packages", org(slug)), &q)
            .await
    }

    pub async fn org_handover(&self, slug: &str) -> Result<Value> {
        self.post_no_body_json(&format!("{}/handover", org(slug)))
            .await
    }

    pub async fn me_orgs(&self) -> Result<Value> {
        self.get("/api/v1/me/orgs").await
    }
}
