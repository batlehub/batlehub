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
    #[schema(value_type = Object)]
    pub attributes: serde_json::Value,
}

#[derive(Serialize, ToSchema, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Maven2Attributes {
    pub extension: String,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maven2: Option<Maven2Attributes>,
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
    pub tags: Vec<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PageComponentXo {
    pub items: Vec<ComponentXo>,
    pub continuation_token: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PageAssetXo {
    pub items: Vec<AssetXo>,
    pub continuation_token: Option<String>,
}
