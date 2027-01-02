//! `[compat.nexus]` and `[registries.compat]` (RFC 0059 §4.1).

use anyhow::{bail, Result};
use serde::Deserialize;

use batlehub_core::services::nexus_layout::{is_valid_nexus_name, nexus_layout};

use super::AppConfig;

/// `[compat]`: the other products' URL shapes this instance answers.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompatConfig {
    /// `[compat.nexus]`: Nexus Repository URLs (RFC 0059).
    #[serde(default)]
    pub nexus: NexusCompatConfig,
}

/// `[compat.nexus]`.
///
/// ```toml
/// [compat.nexus]
/// enabled = true   # reserves /repository/ on the main host
/// ```
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NexusCompatConfig {
    /// Serve `/repository/<name>/…` for the Nexus names registries declare.
    /// Off by default: on, the `/repository/` prefix of the main host belongs
    /// to this layer.
    #[serde(default)]
    pub enabled: bool,
}

/// `[registries.compat]`.
///
/// ```toml
/// [registries.compat]
/// nexus = ["npm-group", "npm-hosted"]
/// ```
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegistryCompatConfig {
    /// The Nexus repository names this registry answers under
    /// `/repository/<name>/`, matched exactly and case-sensitively. Several,
    /// because a Nexus hosted repository and its group often become one
    /// registry.
    #[serde(default)]
    pub nexus: Vec<String>,
}

/// One `/repository/<name>/` binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NexusBinding {
    pub name: String,
    pub registry: String,
    pub kind: batlehub_core::entities::RegistryKind,
}

impl AppConfig {
    /// Every Nexus name this config serves; empty while `[compat.nexus]` is
    /// off. Assumes [`AppConfig::validate`] has run.
    pub fn nexus_bindings(&self) -> Vec<NexusBinding> {
        if !self.compat.nexus.enabled {
            return Vec::new();
        }
        self.registries
            .iter()
            .flat_map(|r| {
                r.compat.nexus.iter().map(|name| NexusBinding {
                    name: name.clone(),
                    registry: r.name.clone(),
                    kind: r.registry_type,
                })
            })
            .collect()
    }

    /// RFC 0059 §4.1 and §6: a Nexus name is one Nexus would accept, belongs
    /// to one registry, and is declared only where it can be served.
    pub(super) fn validate_nexus_compat(&self) -> Result<()> {
        let mut owner: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for registry in &self.registries {
            let names = &registry.compat.nexus;
            if names.is_empty() {
                continue;
            }
            let reg = &registry.name;
            if !self.compat.nexus.enabled {
                bail!(
                    "registry '{reg}': [registries.compat] nexus names are declared but \
                     [compat.nexus] enabled is not true, so nothing would serve them"
                );
            }
            let kind = registry.registry_type;
            if nexus_layout(kind).is_none() {
                bail!(
                    "registry '{reg}': a {kind} registry has no Nexus URL layout yet, so \
                     [registries.compat] nexus cannot be served (RFC 0059 §4.2)"
                );
            }
            // §6: the alias reaches the same /proxy/<name>/ path the operator
            // closed.
            if !registry.path_routing {
                bail!(
                    "registry '{reg}': 'path_routing = false' closes /proxy/{reg}/, and a \
                     Nexus name would open it again under /repository/; drop one of the two"
                );
            }
            for name in names {
                if !is_valid_nexus_name(name) {
                    bail!(
                        "registry '{reg}': Nexus name '{name}' is not one Nexus accepts \
                         (letters, digits, '.', '_' and '-'; not empty, '.' or '..')"
                    );
                }
                if let Some(other) = owner.insert(name, reg) {
                    bail!(
                        "Nexus name '{name}' is declared by both registry '{other}' and \
                         registry '{reg}'; a name routes to exactly one registry"
                    );
                }
            }
        }
        Ok(())
    }
}
