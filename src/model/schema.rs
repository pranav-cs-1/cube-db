//! Serde definitions of the data-model files. The format follows Cube's YAML data model
//! (`cubes:` with `dimensions`, `measures`, `segments` and `joins`), so existing Cube models
//! can be reused with small changes. Unknown keys (e.g. `pre_aggregations`) are ignored.

use serde::Deserialize;

#[derive(Debug, Deserialize, Default)]
pub struct ModelFile {
    #[serde(default)]
    pub cubes: Vec<CubeDef>,
}

#[derive(Debug, Deserialize)]
pub struct CubeDef {
    pub name: String,
    /// Path of the CSV/TSV file backing the cube, relative to the model file.
    #[serde(alias = "sql_table", alias = "sqlTable", alias = "data", alias = "file")]
    pub table: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    #[serde(alias = "shown")]
    pub public: Option<bool>,
    #[serde(default)]
    pub joins: Vec<JoinDef>,
    #[serde(default)]
    pub dimensions: Vec<DimensionDef>,
    #[serde(default)]
    pub measures: Vec<MeasureDef>,
    #[serde(default)]
    pub segments: Vec<SegmentDef>,
}

#[derive(Debug, Deserialize)]
pub struct JoinDef {
    pub name: String,
    pub relationship: String,
    pub sql: String,
}

#[derive(Debug, Deserialize)]
pub struct DimensionDef {
    pub name: String,
    pub sql: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, alias = "primaryKey")]
    pub primary_key: bool,
    pub title: Option<String>,
    pub description: Option<String>,
    pub format: Option<serde_yaml::Value>,
    #[serde(alias = "shown")]
    pub public: Option<bool>,
    pub case: Option<CaseDef>,
}

#[derive(Debug, Deserialize)]
pub struct CaseDef {
    pub when: Vec<WhenDef>,
    #[serde(rename = "else")]
    pub otherwise: Option<LabelDef>,
}

#[derive(Debug, Deserialize)]
pub struct WhenDef {
    pub sql: String,
    pub label: String,
}

#[derive(Debug, Deserialize)]
pub struct LabelDef {
    pub label: String,
}

#[derive(Debug, Deserialize)]
pub struct MeasureDef {
    pub name: String,
    pub sql: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub format: Option<serde_yaml::Value>,
    #[serde(default)]
    pub filters: Vec<SqlFilterDef>,
    #[serde(alias = "shown")]
    pub public: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SqlFilterDef {
    pub sql: String,
}

#[derive(Debug, Deserialize)]
pub struct SegmentDef {
    pub name: String,
    pub sql: String,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// Cube allows `format` to be a string (`currency`, `percent`) or an object. Only strings are kept.
pub fn format_name(v: &Option<serde_yaml::Value>) -> Option<String> {
    v.as_ref().and_then(|v| v.as_str()).map(str::to_string)
}
