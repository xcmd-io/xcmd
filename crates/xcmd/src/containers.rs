//! Discover container providers and match their advertised file rules.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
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
        if self.key == "zip" || self.key == "tar" {
            command.env("XCMD_TEST_PLUGIN", format!("{}-fixture", self.key));
        }
        command
    }
}

/// Finds standalone container-capable plugins and the bundled ZIP provider.
pub fn find(name: &str, prefix: &[u8], cancelled: &AtomicBool) -> io::Result<(String, Command)> {
    let exe = std::env::current_exe()?;
    let directory = exe
        .parent()
        .ok_or_else(|| io::Error::other("Cannot find plugin directory"))?;
    #[cfg(not(test))]
    let mut commands: Vec<_> = ["zip", "tar", "gz", "xz", "7z", "rar"].into_iter().map(|key| {
        let standalone = directory.join(format!("xcmd-plugin-{key}{}", std::env::consts::EXE_SUFFIX));
        if standalone.is_file() {
            (key.to_owned(), standalone, Vec::new())
        } else {
            (key.to_owned(), exe.clone(), vec!["--plugin".into(), key.into()])
        }
    }).collect();
    #[cfg(test)]
    let mut commands: Vec<_> = {
        ["zip", "tar"].into_iter().map(|key| (
            key.to_owned(),
            exe.clone(),
            vec![
                "--exact".into(),
                "app::key_tests::plugin_fixture".into(),
                "--nocapture".into(),
                "--".into(),
            ],
        )).collect()
    };
    commands.extend(standalone_providers(directory)?);
    commands.sort_by(|a, b| a.0.cmp(&b.0));
    let (providers, failures) = discover(commands, cancelled)?;
    let provider = choose(&providers, name, prefix).map_err(|error| {
        if error.kind() == io::ErrorKind::Unsupported && !failures.is_empty() {
            io::Error::new(error.kind(), format!("{error}; {}", failures.join("; ")))
        } else {
            error
        }
    })?;
    let mut command = provider.command();
    command.env("XCMD_CONTAINER_NAME", name);
    Ok((provider.key.clone(), command))
}

fn discover(
    commands: Vec<(String, PathBuf, Vec<String>)>,
    cancelled: &AtomicBool,
) -> io::Result<(Vec<Provider>, Vec<String>)> {
    let mut providers = Vec::new();
    let mut failures = Vec::new();
    for (key, executable, args) in commands {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Mount cancelled"));
        }
        let mut command = Command::new(&executable);
        command.args(&args);
        #[cfg(test)]
        if key == "zip" || key == "tar" {
            command.env("XCMD_TEST_PLUGIN", format!("{key}-fixture"));
        }
        let host = match PluginHost::spawn_cancellable(command, Arc::new(|| {}), cancelled) {
            Ok(host) => host,
            Err(_) if cancelled.load(Ordering::Acquire) => {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Mount cancelled"));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => {
                let message = format!("Cannot inspect plugin {key}: {error}");
                eprintln!("xcmd: {message}");
                failures.push(message);
                continue;
            }
        };
        let Some(rules) = host.info.container.clone() else {
            continue;
        };
        if !rules.is_valid() {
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
    Ok((providers, failures))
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
        let Some(key) = stem.strip_prefix("xcmd-plugin-") else {
            continue;
        };
        if key.is_empty() || ["zip", "tar", "gz", "xz", "7z", "rar"].contains(&key) {
            continue;
        }
        commands.push((key.to_owned(), entry.path(), Vec::new()));
    }
    Ok(commands)
}

fn choose<'a>(providers: &'a [Provider], name: &str, prefix: &[u8]) -> io::Result<&'a Provider> {
    let by_content: Vec<_> = providers
        .iter()
        .filter(|p| p.rules.matches_content(prefix))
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
                signatures: vec![xcmd_protocol::ContainerSignature { offset: 0, bytes: prefix.into() }],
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
    fn tar_signature_selects_provider_without_extension() {
        let tar = Provider {
            key: "tar".into(),
            executable: PathBuf::from("tar"),
            args: Vec::new(),
            rules: xcmd_plugin_tar::plugin_info().container.unwrap(),
        };
        let zip = provider("zip", "zip", "504b0304");
        let providers = vec![tar, zip];
        for header in [tar::Header::new_ustar(), tar::Header::new_gnu()] {
            assert_eq!(choose(&providers, "archive.bin", header.as_bytes()).unwrap().key, "tar");
            assert_eq!(choose(&providers, "archive.zip", header.as_bytes()).unwrap().key, "tar");
            assert!(choose(&providers, "archive.bin", &header.as_bytes()[..262]).is_err());
        }
        assert_eq!(choose(&providers, "old.tar", &[0; 512]).unwrap().key, "tar");
    }

    #[test]
    fn rar_signatures_select_provider_without_extension() {
        let rar = Provider {
            key: "rar".into(),
            executable: PathBuf::from("rar"),
            args: Vec::new(),
            rules: xcmd_plugin_rar::plugin_info().container.unwrap(),
        };
        let zip = provider("zip", "zip", "504b0304");
        let providers = vec![rar, zip];
        for signature in [&b"RE~^"[..], &b"Rar!\x1a\x07\x00"[..], &b"Rar!\x1a\x07\x01\x00"[..]] {
            assert_eq!(choose(&providers, "archive.zip", signature).unwrap().key, "rar");
        }
    }

    #[test]
    fn discovers_independent_container_plugins_in_directory() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = format!("xcmd-plugin-example{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(dir.path().join(&plugin), b"").unwrap();
        std::fs::write(dir.path().join(format!("xcmd-container-old{}", std::env::consts::EXE_SUFFIX)), b"").unwrap();
        std::fs::write(dir.path().join(format!("xcmd-plugin-zip{}", std::env::consts::EXE_SUFFIX)), b"").unwrap();
        let providers = standalone_providers(dir.path()).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].0, "example");
        assert_eq!(providers[0].1, dir.path().join(plugin));
    }

    #[test]
    fn plugin_probe_fixture() {
        use std::io::{BufRead, Write};
        let Some(mode) = std::env::args().skip_while(|arg| arg != "--").nth(1) else {
            return;
        };
        if mode == "fail" {
            return;
        }
        println!();
        for line in std::io::stdin().lock().lines() {
            let line = line.unwrap();
            if let Ok(xcmd_protocol::Request::Hello { id, .. }) = xcmd_protocol::Request::from_line(&line) {
                let mut info = xcmd_plugin_local::info();
                if mode == "container" {
                    info.container = xcmd_plugin_zip::plugin_info().container;
                } else if mode == "tar" {
                    info.container = xcmd_plugin_tar::plugin_info().container;
                } else if mode == "invalid" {
                    let mut rules = xcmd_plugin_tar::plugin_info().container.unwrap();
                    rules.signatures[0].offset = 4095;
                    info.container = Some(rules);
                }
                println!("{}", xcmd_protocol::Response::Hello { id, info: Box::new(info) }.to_line());
                std::io::stdout().flush().unwrap();
                return;
            }
        }
    }

    #[test]
    fn detects_capabilities_and_skips_failed_plugins() {
        let executable = std::env::current_exe().unwrap();
        let commands = ["ordinary", "fail", "container"].into_iter().map(|mode| {
            (
                mode.to_owned(),
                executable.clone(),
                vec!["--exact".into(), "containers::tests::plugin_probe_fixture".into(), "--nocapture".into(), "--".into(), mode.into()],
            )
        }).collect();
        let (providers, failures) = discover(commands, &AtomicBool::new(false)).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(choose(&providers, "archive.zip", b"").unwrap().key, "container");
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("fail"), "{failures:?}");
    }

    #[test]
    fn discovers_offset_signatures_and_rejects_out_of_range_rules() {
        let executable = std::env::current_exe().unwrap();
        let command = |mode: &str| (mode.to_owned(), executable.clone(),
            vec!["--exact".into(), "containers::tests::plugin_probe_fixture".into(), "--nocapture".into(), "--".into(), mode.into()]);
        let (providers, _) = discover(vec![command("tar")], &AtomicBool::new(false)).unwrap();
        assert_eq!(choose(&providers, "archive.bin", tar::Header::new_ustar().as_bytes()).unwrap().key, "tar");
        assert!(discover(vec![command("invalid")], &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn cancelled_discovery_does_not_skip_the_cancellation() {
        let commands = vec![("plugin".into(), std::env::current_exe().unwrap(), Vec::new())];
        let error = discover(commands, &AtomicBool::new(true)).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }
}
