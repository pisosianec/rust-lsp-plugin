//! Compatibility inputs that can change without replacing the server configuration.

use super::{ServerError, WorkspaceSessionConfig};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::{env, fs};

pub(super) fn env_key(key: &OsStr) -> OsString {
    if cfg!(windows) {
        key.to_ascii_uppercase()
    } else {
        key.to_owned()
    }
}

// Canonicalization resolves links and asks the filesystem for the actual component
// spelling. Fold only the drive or UNC authority, never a case-sensitive directory.
#[cfg(windows)]
pub(super) fn root_key(root: &Path) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut parts = root.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return root.to_owned();
    };
    let key = match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
            OsString::from(format!(r"\\?\{}:\", char::from(drive.to_ascii_uppercase())))
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            let mut key = OsString::from(r"\\?\UNC\");
            key.push(server.to_ascii_lowercase());
            key.push(r"\");
            key.push(share.to_ascii_lowercase());
            key.push(r"\");
            key
        }
        _ => return root.to_owned(),
    };
    let mut key = PathBuf::from(key);
    key.extend(parts.filter(|part| !matches!(part, Component::RootDir)));
    key
}

#[cfg(not(windows))]
pub(super) fn root_key(root: &Path) -> PathBuf {
    root.to_owned()
}

type Environment = BTreeMap<OsString, OsString>;

// Do not derive Debug. The inherited environment can contain private values.
// Program arguments, explicit overrides, access scope and timeouts are fixed for
// the lifetime of a registry generation.
#[derive(PartialEq, Eq)]
pub(super) struct LaunchIdentity {
    pub program: PathBuf,
    environment: Environment,
    files: BTreeMap<PathBuf, FileIdentity>,
}

#[derive(PartialEq, Eq)]
struct FileIdentity {
    target: PathBuf,
    size: u64,
    modified: SystemTime,
}

fn unavailable(_: std::io::Error) -> ServerError {
    ServerError::internal("cannot inspect analysis inputs")
}

impl LaunchIdentity {
    pub fn read(root: &Path, config: &WorkspaceSessionConfig) -> Result<Self, ServerError> {
        // Include CARGO_BUILD_TARGET, RUSTUP_TOOLCHAIN, flags, wrappers, output
        // directories and even custom variables read by build scripts.
        let mut environment: Environment = env::vars_os()
            .map(|(key, value)| (env_key(&key), value))
            .collect();
        environment.extend(config.envs.clone());

        // Keep the invoked name for rustup proxies, even when it is a symlink.
        let program = executable(&config.program, &environment, Path::new(""))
            .ok_or_else(|| ServerError::internal("analyzer executable is unavailable"))?;
        let mut identity = Self {
            program,
            environment,
            files: BTreeMap::new(),
        };

        identity.track(identity.program.clone())?;
        for (key, default) in [
            ("RUSTC", "rustc"),
            ("CARGO", "cargo"),
            ("RUSTC_WRAPPER", ""),
            ("RUSTC_WORKSPACE_WRAPPER", ""),
        ] {
            let name = identity
                .environment
                .get(OsStr::new(key))
                .map_or(OsStr::new(default), OsString::as_os_str);
            if !name.is_empty()
                && let Some(path) = executable(name, &identity.environment, root)
            {
                identity.track(path)?;
            }
        }

        // Cargo target, flags and wrappers can also come from hierarchical config.
        // Track selectors without sending file contents to the analyzer or to logs.
        for dir in root.ancestors() {
            identity.track(dir.join("rust-toolchain"))?;
            identity.track(dir.join("rust-toolchain.toml"))?;
            identity.track_cargo_config(&dir.join(".cargo"))?;
        }
        if let Some(cargo) = identity.home(root, "CARGO_HOME", ".cargo") {
            identity.track_cargo_config(&cargo)?;
        }
        if let Some(rustup) = identity.home(root, "RUSTUP_HOME", ".rustup") {
            identity.track(rustup.join("settings.toml"))?;
            identity.track_toolchains(&rustup.join("toolchains"))?;
        }
        Ok(identity)
    }

    fn home(&self, root: &Path, key: &str, fallback: &str) -> Option<PathBuf> {
        if let Some(path) = self.environment.get(OsStr::new(key)) {
            return Some(root.join(path));
        }
        let user = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        self.environment
            .get(OsStr::new(user))
            .map(|path| Path::new(path).join(fallback))
    }

    fn track_cargo_config(&mut self, dir: &Path) -> Result<(), ServerError> {
        self.track(dir.join("config"))?;
        self.track(dir.join("config.toml"))
    }

    // A rustup proxy can stay unchanged across toolchain upgrades. Conservatively
    // track installed binaries without running rustup or duplicating its selection rules.
    fn track_toolchains(&mut self, dir: &Path) -> Result<(), ServerError> {
        let installed = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(unavailable(error)),
        };
        for entry in installed {
            let bin = entry.map_err(unavailable)?.path().join("bin");
            for executable in ["rust-analyzer", "rustc", "cargo"] {
                self.track(bin.join(format!("{executable}{}", env::consts::EXE_SUFFIX)))?;
            }
        }
        Ok(())
    }

    fn track(&mut self, path: PathBuf) -> Result<(), ServerError> {
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(());
            }
            Err(error) => return Err(unavailable(error)),
        };
        let file = FileIdentity {
            target: fs::canonicalize(&path).map_err(unavailable)?,
            size: metadata.len(),
            modified: metadata.modified().map_err(unavailable)?,
        };
        self.files.insert(path, file);
        Ok(())
    }
}

fn executable(name: &OsStr, environment: &Environment, cwd: &Path) -> Option<PathBuf> {
    let mut path = PathBuf::from(name);
    if cfg!(windows) && path.extension().is_none() {
        path.set_extension("exe");
    }
    if path.components().count() > 1 {
        return std::path::absolute(cwd.join(path)).ok();
    }
    let search = environment.get(OsStr::new("PATH"))?;
    env::split_paths(search)
        .map(|dir| cwd.join(dir).join(&path))
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| std::path::absolute(candidate).ok())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn drive_and_unc_keys_preserve_distinct_directories_and_shares() {
        let key = |root: &str| root_key(Path::new(root));
        assert_eq!(key("d:/work/a"), key(r"\\?\D:\work\a\"));
        assert_eq!(key("//HOST/Share/a"), key(r"\\?\UNC\host\share\a"));
        assert_ne!(key("//host/one/a"), key("//host/two/a"));
        assert_ne!(key("D:/work/a"), key("D:/work/A"));
        assert_ne!(key("D:/work/a"), key("D:/work/b"));
    }
}
