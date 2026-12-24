//! Only forward the workspace's Cargo feature selection to the LSP client.

use super::ServerError;
use serde::Deserialize;
use serde_json::Value;
use std::{fs, io::ErrorKind, path::Path};

const CONFIG_FILE: &str = "rust-analyzer.toml";

#[derive(Deserialize)]
struct Settings {
    #[serde(default)]
    cargo: Cargo,
}

#[derive(Default, Deserialize)]
struct Cargo {
    features: Option<Value>,
}

pub(super) fn read(root: &Path) -> Result<Option<Value>, ServerError> {
    let contents = match fs::read_to_string(root.join(CONFIG_FILE)) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ServerError::invalid_input(format!(
                "Cannot read {CONFIG_FILE}: {error}"
            )));
        }
    };
    // TOML errors can include the original source and unrelated settings.
    let settings: Settings = toml::from_str(&contents).map_err(|_| {
        ServerError::invalid_input(format!("Invalid TOML or cargo table in {CONFIG_FILE}"))
    })?;
    let features = settings.cargo.features;
    match &features {
        None => Ok(None),
        Some(Value::String(mode)) if mode == "all" => Ok(features),
        Some(Value::Array(names)) if names.iter().all(valid_feature) => Ok(features),
        _ => Err(ServerError::invalid_input(format!(
            "Expected cargo.features in {CONFIG_FILE} to be \"all\" or a list of feature names"
        ))),
    }
}

fn valid_feature(value: &Value) -> bool {
    value.as_str().is_some_and(|name| {
        !name.is_empty()
            && !name.starts_with('-')
            && !name.contains([',', '\0'])
            && !name.contains(char::is_whitespace)
    })
}
