//! Nexus Repository REST v1 shapes (RFC 0059 §4.3), field for field.

use std::collections::BTreeMap;

use serde::Serialize;
use utoipa::ToSchema;

#[derive(Serialize, ToSchema, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryXo {
    pub name: String,
    pub format: String,
    /// `hosted`, `proxy` or `group`.
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub online: bool,
    #[schema(value_type = Object)]
    pub attributes: serde_json::Value,
}

#[derive(Serialize, ToSchema, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Maven2Attributes {
    pub extension: String,
    /// The version, or `X-SNAPSHOT` for a timestamped snapshot.
    pub base_version: String,
    pub group_id: String,
    pub artifact_id: String,
    pub version: String,
}

#[derive(Serialize, ToSchema, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AssetXo {
    pub download_url: String,
    pub path: String,
    pub id: String,
    pub repository: String,
    pub format: String,
    /// `sha1`, `sha256` where this instance recorded them. MD5 is never
    /// computed for this.
    pub checksum: BTreeMap<String, String>,
    pub content_type: String,
    pub last_modified: String,
    pub last_downloaded: Option<String>,
    pub uploader: Option<String>,
    pub uploader_ip: Option<String>,
    pub file_size: Option<u64>,
    pub blob_created: String,
    pub blob_updated: String,
    pub last_verified: Option<String>,
    /// A proxy's upstream URL for the asset; always null here, as on a
    /// Nexus hosted repository.
    pub registry_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maven2: Option<Maven2Attributes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub npm: Option<NpmAttributes>,
}

#[derive(Serialize, ToSchema, Clone)]
pub struct NpmAttributes {
    pub name: String,
    pub version: String,
}

#[derive(Serialize, ToSchema, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ComponentXo {
    pub id: String,
    pub repository: String,
    pub format: String,
    pub group: Option<String>,
    pub name: String,
    pub version: String,
    pub assets: Vec<AssetXo>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PageComponentXo {
    pub items: Vec<ComponentXo>,
    pub continuation_token: Option<String>,
    /// How many components the search matched, of those the caller may read;
    /// `search` only, as on Nexus.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PageAssetXo {
    pub items: Vec<AssetXo>,
    pub continuation_token: Option<String>,
}
