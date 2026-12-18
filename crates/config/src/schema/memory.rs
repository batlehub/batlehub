//! The checks that depend on the process's memory limit (RFC 0058 §4.1,
//! §4.3): the `huggingface` transfer-budget minimum, `security.scan-buffer`,
//! `server.memory-limit-unknown`, and `storage.s3-part-ceiling`.
//!
//! The limit is `[server] memory_limit_bytes`, else the cgroup's
//! `memory.max`, which only the server can read: it records what it read
//! once at startup with [`set_detected_memory_limit`], before the config is
//! loaded. A process that never probed (the CLI's `explain-config`, a test)
//! skips the checks that need the cgroup rather than judge another
//! process's memory by its own.

use std::sync::OnceLock;

use anyhow::{bail, Result};
use batlehub_core::entities::RegistryKind;
use batlehub_core::services::hot_config::{DEFAULT_ARTIFACT_LIMIT_BYTES, S3_PART_CEILING_BYTES};
use batlehub_core::services::transfer_budget;

use super::security::ProcessRole;
use super::storage::{StorageBackendConfig, StoragesConfig};
use super::warnings::{self, ConfigWarning};
use super::{AppConfig, RegistryConfig};

const MIB: u64 = 1024 * 1024;

/// What the server read from its cgroup: `Some(None)` is "probed, no limit".
static DETECTED: OnceLock<Option<u64>> = OnceLock::new();

/// Record the cgroup limit this process runs under, once, before the config
/// is loaded. A second call is ignored.
pub fn set_detected_memory_limit(limit: Option<u64>) {
    let _ = DETECTED.set(limit);
}

/// What [`set_detected_memory_limit`] recorded; `None` when never probed.
fn detected() -> Option<Option<u64>> {
    DETECTED.get().copied()
}

impl AppConfig {
    /// `[worker] scan_max_bytes`, else today's cap: `[limits]
    /// max_artifact_size_bytes`, else 500 MiB.
    pub fn effective_scan_max_bytes(&self) -> u64 {
        self.worker
            .scan_max_bytes
            .or(self.limits.max_artifact_size_bytes)
            .unwrap_or(DEFAULT_ARTIFACT_LIMIT_BYTES)
    }

    /// The memory limit the budget is sized from: the override, else the
    /// cgroup's (`cgroup`), else unknown.
    pub fn memory_limit(&self, cgroup: Option<u64>) -> Option<u64> {
        self.server.memory_limit_bytes.or(cgroup)
    }

    /// RFC 0056's git budget, when a registry serves git: it shares the pod.
    pub fn git_memory_budget(&self) -> Option<u64> {
        self.registries
            .iter()
            .any(|r| r.git.as_ref().is_some_and(|g| g.enabled))
            .then_some(self.server.git.memory_budget_bytes)
    }

    /// The transfer budget's permits under the cgroup limit `cgroup`.
    pub fn transfer_permits(&self, cgroup: Option<u64>) -> u32 {
        transfer_budget::permits_for(self.memory_limit(cgroup), self.git_memory_budget())
    }

    /// Whether `registry`'s artifacts are stored on S3.
    pub fn registry_routes_to_s3(&self, registry: &RegistryConfig) -> bool {
        let backend = match &self.storage {
            StoragesConfig::Single(b) => Some(b),
            StoragesConfig::Multi(m) => {
                let name = registry.storage.as_deref().unwrap_or(&m.default);
                m.backends
                    .iter()
                    .find(|b| b.name == name)
                    .map(|b| &b.config)
            }
        };
        matches!(backend, Some(StorageBackendConfig::S3(_)))
    }

    /// The load errors that need the limit, under the probe `detected`
    /// (`None`: never probed, nothing to judge the budget against).
    pub(super) fn validate_memory_with(&self, detected: Option<Option<u64>>) -> Result<()> {
        let Some(cgroup) = detected.or(self.server.memory_limit_bytes.map(|_| None)) else {
            return Ok(());
        };
        let Some(reg) = self
            .registries
            .iter()
            .find(|r| r.registry_type == RegistryKind::Huggingface)
        else {
            return Ok(());
        };
        if self.transfer_permits(cgroup) < transfer_budget::MIN_PERMITS {
            let need = transfer_budget::minimum_limit(self.git_memory_budget()) / MIB;
            let found = self
                .memory_limit(cgroup)
                .unwrap_or(transfer_budget::UNKNOWN_LIMIT_BYTES)
                / MIB;
            bail!(
                "registry '{}' needs at least {need} MiB of memory limit (found {found}); see the \
                 chart's resources note",
                reg.name
            );
        }
        Ok(())
    }

    pub(super) fn validate_memory(&self) -> Result<()> {
        self.validate_memory_with(detected())
    }

    /// The warnings of RFC 0058 §4.3 that read the limit or the storage
    /// routing, under the probe `detected`.
    pub(super) fn memory_warnings_with(
        &self,
        detected: Option<Option<u64>>,
        out: &mut Vec<ConfigWarning>,
    ) {
        for (i, reg) in self.registries.iter().enumerate() {
            let limit = reg
                .max_artifact_size_bytes
                .or(self.limits.max_artifact_size_bytes)
                .unwrap_or(DEFAULT_ARTIFACT_LIMIT_BYTES);
            // A Hub proxy assembles nothing above the ceiling: every such file
            // is above xet_above_bytes, read over Xet as 64 MiB xorb ranges.
            let xet_only = reg.registry_type == RegistryKind::Huggingface
                && reg.mode == super::RegistryMode::Proxy;
            if limit > S3_PART_CEILING_BYTES && !xet_only && self.registry_routes_to_s3(reg) {
                out.push(ConfigWarning::new(
                    warnings::STORAGE_S3_PART_CEILING,
                    format!("registries[{i}].max_artifact_size_bytes"),
                    format!(
                        "registry '{}' allows {limit}-byte artifacts on S3, which assembles at \
                         most {S3_PART_CEILING_BYTES} bytes (10 000 parts of 8 MiB): a larger \
                         file is refused as it crosses that ceiling. This becomes a load error \
                         in the next release",
                        reg.name
                    ),
                ));
            }
        }
        let Some(cgroup) = detected else {
            return;
        };
        let limit = self.memory_limit(cgroup);
        let has_hf = self
            .registries
            .iter()
            .any(|r| r.registry_type == RegistryKind::Huggingface);
        if has_hf && limit.is_none() {
            out.push(ConfigWarning::new(
                warnings::SERVER_MEMORY_LIMIT_UNKNOWN,
                "server.memory_limit_bytes",
                format!(
                    "no cgroup memory limit and no [server] memory_limit_bytes: the transfer \
                     budget assumes {} MiB; set [server] memory_limit_bytes to this process's \
                     real limit",
                    transfer_budget::UNKNOWN_LIMIT_BYTES / MIB
                ),
            ));
        }
        let byte_scanner = self.registries.iter().any(|r| {
            r.security.as_ref().is_some_and(|s| {
                s.scanners
                    .iter()
                    .any(|n| self.scanners.get(n).is_some_and(|c| c.reads_bytes()))
            })
        });
        let worker = self.server.roles.contains(&ProcessRole::Worker);
        let buffer = self
            .effective_scan_max_bytes()
            .saturating_mul(u64::from(self.worker.max_concurrent));
        let limit = limit.unwrap_or(transfer_budget::UNKNOWN_LIMIT_BYTES);
        if byte_scanner && worker && buffer > limit / 4 {
            out.push(ConfigWarning::new(
                warnings::SECURITY_SCAN_BUFFER,
                "worker.scan_max_bytes",
                format!(
                    "[worker] scan_max_bytes × max_concurrent = {buffer} bytes may be held at \
                     once, more than a quarter of the {limit}-byte memory limit: run the worker \
                     in its own pod (worker.enabled in the chart), raise the limit, or lower \
                     scan_max_bytes"
                ),
            ));
        }
    }

    pub(super) fn memory_warnings(&self, out: &mut Vec<ConfigWarning>) {
        self.memory_warnings_with(detected(), out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
        [database]
        type = "postgresql"
        url = "postgresql://localhost/test"

        [server]
        host = "127.0.0.1"
        port = 8080
    "#;

    const FS: &str = "[storage]\ntype = \"filesystem\"\npath = \"/tmp/x\"\n";
    const S3: &str = "[storage]\ntype = \"s3\"\nbucket = \"b\"\nregion = \"r\"\n";

    fn cfg(storage: &str, extra: &str) -> AppConfig {
        toml::from_str(&format!("{BASE}\n{storage}\n{extra}")).unwrap()
    }

    fn codes(c: &AppConfig, detected: Option<Option<u64>>) -> Vec<String> {
        let mut out = Vec::new();
        c.memory_warnings_with(detected, &mut out);
        out.into_iter().map(|w| w.code).collect()
    }

    const HF: &str = r#"
        [[registries]]
        name = "hf"
        type = "huggingface"
        max_artifact_size_bytes = 50000000000
    "#;

    #[test]
    fn scan_max_bytes_defaults_to_todays_cap() {
        assert_eq!(cfg(FS, "").effective_scan_max_bytes(), 500 * MIB);
        let c = cfg(FS, "[limits]\nmax_artifact_size_bytes = 7\n");
        assert_eq!(c.effective_scan_max_bytes(), 7);
        let c = cfg(
            FS,
            "[limits]\nmax_artifact_size_bytes = 7\n[worker]\nscan_max_bytes = 9\n",
        );
        assert_eq!(c.effective_scan_max_bytes(), 9);
    }

    #[test]
    fn the_budget_minimum_is_judged_only_with_a_known_probe() {
        let c = cfg(FS, HF);
        // Never probed (the CLI): nothing to judge.
        assert!(c.validate_memory_with(None).is_ok());
        // 256 MiB: under the minimum, named.
        let e = c
            .validate_memory_with(Some(Some(256 * MIB)))
            .unwrap_err()
            .to_string();
        assert!(e.contains("registry 'hf' needs at least 352 MiB"), "{e}");
        assert!(e.contains("found 256"), "{e}");
        assert!(c.validate_memory_with(Some(Some(1024 * MIB))).is_ok());
        // No limit at all assumes 1 GiB, which is enough.
        assert!(c.validate_memory_with(Some(None)).is_ok());
        // The override wins over the cgroup, and is judged even unprobed.
        let mut low = cfg(FS, HF);
        low.server.memory_limit_bytes = Some(256 * MIB);
        assert!(low.validate_memory_with(None).is_err());
        assert!(low.validate_memory_with(Some(Some(4096 * MIB))).is_err());
        // No huggingface registry: no minimum.
        assert!(cfg(FS, "")
            .validate_memory_with(Some(Some(64 * MIB)))
            .is_ok());
    }

    #[test]
    fn memory_limit_unknown_warns_only_for_huggingface_and_a_probed_absence() {
        let c = cfg(FS, HF);
        assert!(codes(&c, Some(None)).contains(&warnings::SERVER_MEMORY_LIMIT_UNKNOWN.to_owned()));
        assert!(!codes(&c, Some(Some(1024 * MIB)))
            .contains(&warnings::SERVER_MEMORY_LIMIT_UNKNOWN.to_owned()));
        assert!(!codes(&c, None).contains(&warnings::SERVER_MEMORY_LIMIT_UNKNOWN.to_owned()));
        assert!(!codes(&cfg(FS, ""), Some(None))
            .contains(&warnings::SERVER_MEMORY_LIMIT_UNKNOWN.to_owned()));
    }

    #[test]
    fn scan_buffer_warns_with_a_byte_scanner_in_a_worker_process() {
        let sec = r#"
            [scanners.tv]
            type = "trivy"
            endpoint = "http://trivy:4954"

            [[registries]]
            name = "npm"
            type = "npm"
            upstream = "https://registry.npmjs.org"
            [registries.security]
            scanners = ["tv"]
            required_scanners = ["tv"]
        "#;
        let c = cfg(FS, sec);
        // 500 MiB × 4 against a quarter of 1 GiB.
        assert!(
            codes(&c, Some(Some(1024 * MIB))).contains(&warnings::SECURITY_SCAN_BUFFER.to_owned())
        );
        assert!(!codes(&c, Some(Some(16 * 1024 * MIB)))
            .contains(&warnings::SECURITY_SCAN_BUFFER.to_owned()));
        // Proxy role only: the worker is elsewhere.
        let proxy = cfg(FS, sec).with_roles(vec![ProcessRole::Proxy]);
        assert!(!codes(&proxy, Some(Some(1024 * MIB)))
            .contains(&warnings::SECURITY_SCAN_BUFFER.to_owned()));
        // osv reads no bytes.
        let osv = sec.replace(
            "type = \"trivy\"\n            endpoint = \"http://trivy:4954\"",
            "type = \"osv\"",
        );
        assert!(!codes(&cfg(FS, &osv), Some(Some(1024 * MIB)))
            .contains(&warnings::SECURITY_SCAN_BUFFER.to_owned()));
    }

    #[test]
    fn the_s3_part_ceiling_warns_on_s3_only() {
        let big = r#"
            [[registries]]
            name = "files"
            type = "generic"
            upstream = "https://example.com"
            max_artifact_size_bytes = 100000000000
        "#;
        let code = warnings::STORAGE_S3_PART_CEILING.to_owned();
        assert!(codes(&cfg(S3, big), None).contains(&code));
        assert!(!codes(&cfg(FS, big), None).contains(&code));
        let small = big.replace("100000000000", "83886080000");
        assert!(!codes(&cfg(S3, &small), None).contains(&code));
        let hf = HF.replace("50000000000", "500000000000");
        assert!(!codes(&cfg(S3, &hf), None).contains(&code), "read over Xet");
        let hosted = format!("{hf}mode = \"hybrid\"\n");
        assert!(codes(&cfg(S3, &hosted), None).contains(&code));
        // An existing configuration above the ceiling still loads.
        assert!(cfg(S3, big)
            .validate_memory_with(Some(Some(1024 * MIB)))
            .is_ok());
    }

    impl AppConfig {
        fn with_roles(mut self, roles: Vec<ProcessRole>) -> Self {
            self.server.roles = roles;
            self
        }
    }
}
