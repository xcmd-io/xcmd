//! Discover container providers and match their advertised file rules.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use xcmd_core::host::PluginHost;
use xcmd_protocol::ContainerRules;

struct Provider {
    key: String,
    executable: PathBuf,
    args: Vec<String>,
    rules: ContainerRules,
}

impl Provider {
    fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        command.args(&self.args);
        #[cfg(test)]
        if self.key == "zip" {
            command.env("XCMD_TEST_PLUGIN", "zip-fixture");
        }
        command
    }
}

/// Finds standalone `xcmd-container-*` providers and the bundled ZIP provider.
pub fn find(name: &str, prefix: &[u8], cancelled: &AtomicBool) -> io::Result<(String, Command)> {
    let exe = std::env::current_exe()?;
    let directory = exe
        .parent()
        .ok_or_else(|| io::Error::other("Cannot find plugin directory"))?;
    let zip = directory.join(format!("xcmd-plugin-zip{}", std::env::consts::EXE_SUFFIX));
    #[cfg(not(test))]
    let mut commands = if zip.is_file() {
        vec![("zip".to_owned(), zip, Vec::new())]
    } else {
        vec![(
            "zip".to_owned(),
            exe.clone(),
            vec!["--plugin".into(), "zip".into()],
        )]
    };
    #[cfg(test)]
    let mut commands = {
        let _ = zip;
        vec![(
            "zip".to_owned(),
            exe.clone(),
            vec![
                "--exact".into(),
                "app::key_tests::plugin_fixture".into(),
                "--nocapture".into(),
                "--".into(),
            ],
        )]
    };
    commands.extend(standalone_providers(directory)?);
    commands.sort_by(|a, b| a.0.cmp(&b.0));
    let mut providers = Vec::new();
    for (key, executable, args) in commands {
        let mut command = Command::new(&executable);
        command.args(&args).arg("--describe-container");
        #[cfg(test)]
        if key == "zip" {
            command.env("XCMD_TEST_PLUGIN", "zip-fixture");
        }
        let host = PluginHost::spawn_cancellable(command, Arc::new(|| {}), cancelled).map_err(
            |error| {
                io::Error::new(
                    error.kind(),
                    format!("Cannot describe container plugin {key}: {error}"),
                )
            },
        )?;
        let rules = host.info.container.clone().ok_or_else(|| {
            io::Error::other(format!(
                "Container plugin {key} did not advertise container rules"
            ))
        })?;
        if rules
            .extensions
            .iter()
            .any(|extension| extension.is_empty() || extension.contains('.'))
            || rules.prefixes.iter().any(|prefix| {
                prefix.is_empty()
                    || prefix.len() > 8192
                    || !prefix.len().is_multiple_of(2)
                    || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            || (rules.extensions.is_empty() && rules.prefixes.is_empty())
        {
            return Err(io::Error::other(format!(
                "Container plugin {key} advertised invalid rules"
            )));
        }
        providers.push(Provider {
            key,
            executable,
            args,
            rules,
        });
    }
    let provider = choose(&providers, name, prefix)?;
    Ok((provider.key.clone(), provider.command()))
}

fn standalone_providers(directory: &Path) -> io::Result<Vec<(String, PathBuf, Vec<String>)>> {
    let mut commands = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let filename = entry.file_name();
        let Some(filename) = filename.to_str() else {
            continue;
        };
        let Some(stem) = filename.strip_suffix(std::env::consts::EXE_SUFFIX) else {
            continue;
        };
        let Some(key) = stem.strip_prefix("xcmd-container-") else {
            continue;
        };
        if key.is_empty() || key == "zip" {
            continue;
        }
        commands.push((key.to_owned(), entry.path(), Vec::new()));
    }
    Ok(commands)
}

fn choose<'a>(providers: &'a [Provider], name: &str, prefix: &[u8]) -> io::Result<&'a Provider> {
    let by_content: Vec<_> = providers
        .iter()
        .filter(|p| p.rules.matches_prefix(prefix))
        .collect();
    let by_name: Vec<_> = providers
        .iter()
        .filter(|p| p.rules.matches_name(name))
        .collect();
    let matches = if by_content.is_empty() {
        &by_name
    } else {
        &by_content
    };
    match matches.as_slice() {
        [provider] => Ok(provider),
        [] => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "No container plugin recognizes this file",
        )),
        _ => Err(io::Error::other(format!(
            "Multiple container plugins recognize this file: {}",
            matches
                .iter()
                .map(|provider| provider.key.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(key: &str, ext: &str, prefix: &str) -> Provider {
        Provider {
            key: key.into(),
            executable: PathBuf::from(key),
            args: Vec::new(),
            rules: ContainerRules {
                extensions: vec![ext.into()],
                prefixes: vec![prefix.into()],
            },
        }
    }

    #[test]
    fn content_wins_over_extension_and_ambiguous_matches_fail() {
        let providers = vec![
            provider("first", "arc", "aabb"),
            provider("second", "other", "ccdd"),
        ];
        assert_eq!(
            choose(&providers, "file.ARC", &[0xaa, 0xbb]).unwrap().key,
            "first"
        );
        assert_eq!(
            choose(&providers, "file.arc", &[0xcc, 0xdd]).unwrap().key,
            "second"
        );
        assert_eq!(
            choose(&providers, "file.arc", &[1, 2]).unwrap().key,
            "first"
        );
        assert!(choose(&providers, "file.bin", &[1, 2]).is_err());
        let duplicate = vec![
            provider("first", "arc", "aabb"),
            provider("second", "arc", "aabb"),
        ];
        assert!(choose(&duplicate, "file.arc", &[0xaa, 0xbb]).is_err());
    }

    #[test]
    fn discovers_independent_container_plugins_in_directory() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = format!("xcmd-container-example{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(dir.path().join(&plugin), b"").unwrap();
        std::fs::write(dir.path().join("unrelated"), b"").unwrap();
        let providers = standalone_providers(dir.path()).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].0, "example");
        assert_eq!(providers[0].1, dir.path().join(plugin));
    }
}
