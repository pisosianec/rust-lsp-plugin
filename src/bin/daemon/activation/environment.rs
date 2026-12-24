//! Reconstruct the native MCP launch from local values. Never send values
//! over IPC or print the configuration or its parse errors.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::System::Environment::SetEnvironmentVariableW;

const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const TEST_OVERRIDE: &str = "__RUST_LSP_PLUGIN_TEST_BIN";

pub(super) type Environment = BTreeMap<OsString, OsString>;

#[derive(Deserialize)]
struct Config {
    mcp_servers: Servers,
}

#[derive(Deserialize)]
struct Servers {
    #[serde(rename = "rust-lsp-plugin")]
    plugin: Plugin,
}

#[derive(Deserialize)]
struct Plugin {
    command: PathBuf,
    #[serde(default)]
    env: BTreeMap<String, String>,
    enabled: Option<bool>,
}

fn read_config(path: &Path) -> Option<Plugin> {
    if !path.is_absolute() || !path.is_file() {
        return None;
    }
    let mut source = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut source)
        .ok()?;
    if source.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    let config: Config = toml::from_str(&source).ok()?;
    let plugin = config.mcp_servers.plugin;
    (plugin.enabled != Some(false) && plugin.command == env::current_exe().ok()?).then_some(plugin)
}

pub(super) fn names() -> Option<Vec<String>> {
    env::vars_os()
        .map(|(key, _)| key.into_string().ok())
        .collect()
}

pub(super) fn load(path: &Path, names: Vec<String>) -> Option<Environment> {
    let plugin = read_config(path)?;
    select(names, plugin.env, |name| env::var_os(name))
}

fn select(
    names: Vec<String>,
    overrides: BTreeMap<String, String>,
    inherited: impl Fn(&str) -> Option<OsString>,
) -> Option<Environment> {
    let mut configured = BTreeMap::new();
    for (key, value) in overrides {
        if value.contains('\0') || configured.insert(key.to_ascii_uppercase(), value).is_some() {
            return None;
        }
    }
    let mut result = Environment::new();
    for key in names {
        let key = key.to_ascii_uppercase();
        if key.is_empty() || key.contains(['=', '\0']) || key == TEST_OVERRIDE {
            return None;
        }
        let value = configured
            .remove(&key)
            .map(OsString::from)
            .or_else(|| inherited(&key))?;
        if result.insert(OsString::from(key), value).is_some() {
            return None;
        }
    }
    configured.is_empty().then_some(result)
}

pub(super) fn program(environment: &Environment) -> Option<PathBuf> {
    let path = environment.get(OsStr::new("PATH"))?;
    let program = crate::which("rust-analyzer.exe", path)?;
    if !program.is_absolute() {
        return None;
    }
    std::path::absolute(program).ok()
}

// A failed std::env::set_var can include the value in a panic. Keep the
// failure local to activation and never format either input.
fn update(key: &OsStr, value: Option<&OsStr>) -> Option<()> {
    let wide = |text: &OsStr| text.encode_wide().chain([0]).collect::<Vec<_>>();
    let key = wide(key);
    let value = value.map(wide);
    let ptr = value.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
    // SAFETY: the validated, terminated buffers outlive this call. A null
    // value removes the variable from only the current process.
    (unsafe { SetEnvironmentVariableW(key.as_ptr(), ptr) } != 0).then_some(())
}

pub(super) fn apply(environment: Environment) -> Option<()> {
    // Windows permits process environment updates. This dedicated host has
    // finished COM activation, verified the full digest and started no workers.
    // Remove variables absent from the MCP process before launching children.
    for (key, _) in env::vars_os() {
        if !environment.contains_key(&key.to_ascii_uppercase()) {
            update(&key, None)?;
        }
    }
    for (key, value) in &environment {
        update(key, Some(value))?;
    }
    let effective: Environment = env::vars_os()
        .map(|(k, v)| (k.to_ascii_uppercase(), v))
        .collect();
    (effective == environment).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_only_requested_names_and_uses_local_overrides() {
        let options = BTreeMap::from([("Path".into(), "configured".into())]);
        let selected = select(vec!["PATH".into(), "Temp".into()], options, |key| {
            (key == "TEMP").then(|| "inherited".into())
        })
        .unwrap();
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[OsStr::new("PATH")], "configured");
        assert_eq!(selected[OsStr::new("TEMP")], "inherited");
    }

    #[test]
    fn rejects_ambiguous_missing_and_invalid_inputs() {
        for names in [
            vec!["Path", "PATH"],
            vec!["Bad=Key"],
            vec!["A\0B"],
            vec![""],
            vec!["__rust_lsp_plugin_test_bin"],
        ] {
            let names = names.into_iter().map(String::from).collect();
            assert!(select(names, BTreeMap::new(), |_| Some("test".into())).is_none());
        }
        assert!(select(vec!["missing".into()], BTreeMap::new(), |_| None).is_none());
        let options = BTreeMap::from([("required".into(), "value".into())]);
        assert!(select(vec![], options, |_| None).is_none());
    }
}
