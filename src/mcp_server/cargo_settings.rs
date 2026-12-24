//! Read only the workspace's Cargo features and analysis profile opt-in.

use super::ServerError;
use crate::lsp_client::workspace::{ANALYSIS_PROFILE_ARG, CargoSettings};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{fs, io::ErrorKind, path::Path};

const CONFIG_FILE: &str = "rust-analyzer.toml";

#[derive(Deserialize)]
struct Settings {
    #[serde(default)]
    cargo: Map<String, Value>,
}

pub(super) fn read(root: &Path) -> Result<CargoSettings, ServerError> {
    let contents = match fs::read_to_string(root.join(CONFIG_FILE)) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(CargoSettings::default()),
        Err(error) => {
            return Err(ServerError::invalid_input(format!(
                "Cannot read {CONFIG_FILE}: {error}"
            )));
        }
    };
    // TOML errors can include the original source and unrelated settings.
    let Settings { mut cargo } = toml::from_str(&contents).map_err(|_| {
        ServerError::invalid_input(format!("Invalid TOML or cargo table in {CONFIG_FILE}"))
    })?;
    Ok(CargoSettings {
        features: validate_features(cargo.remove("features"))?,
        analysis_profile: analysis_profile(cargo.remove("extraArgs"))?,
    })
}

fn validate_features(features: Option<Value>) -> Result<Option<Value>, ServerError> {
    match &features {
        None => Ok(None),
        Some(Value::String(mode)) if mode == "all" => Ok(features),
        Some(Value::Array(names)) if names.iter().all(valid_feature) => Ok(features),
        _ => Err(ServerError::invalid_input(format!(
            "Expected cargo.features in {CONFIG_FILE} to be \"all\" or a list of feature names"
        ))),
    }
}

fn analysis_profile(extra_args: Option<Value>) -> Result<bool, ServerError> {
    let Some(value) = extra_args else {
        return Ok(false);
    };
    let args: Vec<String> = serde_json::from_value(value).map_err(|_| {
        ServerError::invalid_input(format!(
            "Expected a list of strings for cargo.extraArgs in {CONFIG_FILE}"
        ))
    })?;
    match args.as_slice() {
        [arg] if arg == ANALYSIS_PROFILE_ARG => Ok(true),
        // Unrelated editor arguments stay local to the editor.
        args if !args.iter().any(|arg| arg.starts_with("--profile")) => Ok(false),
        _ => Err(ServerError::invalid_input(format!(
            "Expected only {ANALYSIS_PROFILE_ARG} in cargo.extraArgs in {CONFIG_FILE}"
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
