use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use reqwest::Url;
use semver::VersionReq;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Command;

use super::super::{
    Runtime, crate_dependencies, find_executable, local_command, runtime_candidates,
    runtime_directories, write_cargo_manifest,
};
use crate::storage::Language;

pub(super) struct Available {
    directories: Arc<[PathBuf]>,
    rust_analyzer: Option<PathBuf>,
    cargo: Option<PathBuf>,
    rustc: Option<PathBuf>,
    pyright: Option<PathBuf>,
    typescript: Option<(PathBuf, TypeScriptMode)>,
    node: bool,
    deno: Option<PathBuf>,
    bun: Option<PathBuf>,
}

impl Available {
    pub(super) fn discover() -> Self {
        let directories = runtime_directories();
        let find = |name| find_executable(name, &directories);
        let tsc = find("tsc");
        let typescript =
            if let Some(native) = tsc.as_ref().filter(|path| is_native_typescript(path)) {
                Some((native.clone(), TypeScriptMode::Native))
            } else {
                find("typescript-language-server").map(|server| {
                    let tsserver = npm_typescript_file(&server, "lib/tsserver.js").or_else(|| {
                        tsc.as_deref()
                            .and_then(|path| npm_typescript_file(path, "lib/tsserver.js"))
                    });
                    (server, TypeScriptMode::Classic(tsserver))
                })
            };
        Self {
            rust_analyzer: find("rust-analyzer"),
            cargo: find(Runtime::Cargo.name()),
            rustc: find(Runtime::Rustc.name()),
            pyright: find("pyright-langserver").or_else(|| find("basedpyright-langserver")),
            typescript,
            node: find(Runtime::Node.name()).is_some(),
            deno: find(Runtime::Deno.name()),
            bun: find(Runtime::Bun.name()),
            directories: directories.into(),
        }
    }

    pub(super) fn plan(&self, language: Language, source: &str) -> Result<Option<Plan>> {
        let (executable, server) = match language {
            Language::Rust => {
                let (Some(executable), Some(cargo), Some(rustc)) =
                    (&self.rust_analyzer, &self.cargo, &self.rustc)
                else {
                    return Ok(None);
                };
                let mut dependencies = crate_dependencies(source)?;
                dependencies.sort_unstable_by_key(|(name, _)| *name);
                let dependencies = dependencies
                    .into_iter()
                    .map(|(name, requirement)| (name.to_owned(), requirement))
                    .collect();
                (
                    executable,
                    Server::Rust {
                        cargo: cargo.clone(),
                        rustc: rustc.clone(),
                        dependencies,
                    },
                )
            }
            Language::Python => {
                let Some(executable) = &self.pyright else {
                    return Ok(None);
                };
                (executable, Server::Python)
            }
            Language::JavaScript => {
                // Match the runtime's selection, not the availability of its language server.
                let runtime = runtime_candidates(Language::JavaScript, source, false)
                    .0
                    .iter()
                    .find(|candidate| match candidate {
                        Runtime::Node => self.node,
                        Runtime::Deno => self.deno.is_some(),
                        Runtime::Bun => self.bun.is_some(),
                        _ => false,
                    });
                match runtime {
                    Some(Runtime::Deno) => {
                        let Some(executable) = &self.deno else {
                            return Ok(None);
                        };
                        (executable, Server::Deno)
                    }
                    Some(Runtime::Node | Runtime::Bun) => {
                        let Some((executable, mode)) = &self.typescript else {
                            return Ok(None);
                        };
                        let bun = if matches!(runtime, Some(Runtime::Bun)) {
                            self.bun.clone()
                        } else {
                            None
                        };
                        (
                            executable,
                            Server::TypeScript {
                                bun,
                                mode: mode.clone(),
                            },
                        )
                    }
                    _ => return Ok(None),
                }
            }
        };
        Ok(Some(Plan {
            executable: executable.clone(),
            server,
            directories: Arc::clone(&self.directories),
        }))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum TypeScriptMode {
    Native,
    Classic(Option<PathBuf>),
}

#[derive(Debug, PartialEq)]
enum Server {
    Rust {
        cargo: PathBuf,
        rustc: PathBuf,
        dependencies: Vec<(String, VersionReq)>,
    },
    Python,
    Deno,
    TypeScript {
        bun: Option<PathBuf>,
        mode: TypeScriptMode,
    },
}

impl Server {
    fn runtime(&self) -> Runtime {
        match self {
            Self::Rust { .. } => Runtime::Rustc,
            Self::Python => Runtime::Python,
            Self::Deno => Runtime::Deno,
            Self::TypeScript { .. } => Runtime::Node,
        }
    }

    fn language_id(&self) -> &'static str {
        match self {
            Self::Rust { .. } => "rust",
            Self::Python => "python",
            Self::Deno | Self::TypeScript { .. } => "javascript",
        }
    }

    fn source_wrapper(&self) -> (&'static str, &'static str) {
        match self {
            Self::Rust { .. } => Runtime::Rustc.source_wrapper(),
            Self::Python => ("INPUT: str = \"\"\n", ""),
            Self::Deno | Self::TypeScript { .. } => ("const INPUT = \"\";\n", ""),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Plan {
    executable: PathBuf,
    server: Server,
    directories: Arc<[PathBuf]>,
}

impl Plan {
    pub(super) fn wrap(&self, source: &str) -> String {
        let (prefix, suffix) = self.server.source_wrapper();
        let mut wrapped = String::with_capacity(prefix.len() + source.len() + suffix.len());
        wrapped.push_str(prefix);
        wrapped.push_str(source);
        wrapped.push_str(suffix);
        wrapped
    }

    pub(super) fn prefix_lines(&self) -> u32 {
        self.server
            .source_wrapper()
            .0
            .bytes()
            .fold(0, |lines, byte| lines + u32::from(byte == b'\n'))
    }

    pub(super) fn start(&self, initial_source: &str) -> Result<Project> {
        let dir = tempfile::tempdir().context("Could not create the language server workspace")?;
        let root = dir
            .path()
            .canonicalize()
            .context("Could not open the language server workspace")?;
        let source_file = self.server.runtime().source_file();
        let path = root.join(source_file);
        let root_uri = Url::from_directory_path(&root)
            .map(String::from)
            .map_err(|()| anyhow!("Could not encode the analysis workspace as a file URI"))?;
        let uri = file_uri(&path)?;
        let (prefix, suffix) = self.server.source_wrapper();
        let mut file = fs::File::create(&path).context("Could not create the analysis document")?;
        file.write_all(prefix.as_bytes())
            .and_then(|()| file.write_all(initial_source.as_bytes()))
            .and_then(|()| file.write_all(suffix.as_bytes()))
            .context("Could not write the analysis document")?;

        let search_path = env::join_paths(self.directories.iter())
            .context("Could not set the language server PATH")?;
        let launcher = match &self.server {
            Server::TypeScript { bun: Some(bun), .. } => bun,
            _ => &self.executable,
        };
        let mut command = local_command(launcher, &root, &search_path);
        let settings = match &self.server {
            Server::Rust {
                cargo,
                rustc,
                dependencies,
            } => {
                let dependencies: Vec<_> = dependencies
                    .iter()
                    .map(|(name, requirement)| (name.as_str(), requirement.clone()))
                    .collect();
                write_cargo_manifest(&root, source_file, &dependencies)
                    .context("Could not write the analysis Cargo manifest")?;
                command
                    .env("CARGO", cargo)
                    .env("RUSTC", rustc)
                    .env("CARGO_NET_OFFLINE", "true")
                    .env("RUSTUP_AUTO_INSTALL", "0");
                // The default sysroot discovery can run `rustup component add rust-src`.
                let sysroot = installed_sysroot(rustc, &root, &search_path)?;
                json!({
                    "cargo": {
                        "sysroot": sysroot,
                        "buildScripts": { "enable": false },
                        "extraEnv": {}
                    },
                    "procMacro": { "enable": false },
                    "checkOnSave": false,
                    "diagnostics": { "enable": false }
                })
            }
            Server::Python => {
                command.arg("--stdio");
                json!({})
            }
            Server::Deno => {
                let config = root.join("deno.json");
                fs::write(&config, r#"{"nodeModulesDir":"none","lock":false}"#)
                    .context("Could not write the analysis Deno configuration")?;
                command
                    .arg("lsp")
                    .env("DENO_NO_UPDATE_CHECK", "1")
                    .env("DENO_NO_PACKAGE_JSON", "1");
                json!({
                    "enable": true,
                    "config": file_uri(&config)?,
                    "cacheOnSave": false,
                    "lint": false,
                    "suggest": { "imports": { "autoDiscover": false, "hosts": {} } }
                })
            }
            Server::TypeScript { bun, mode } => {
                if bun.is_some() {
                    command
                        .args(["run", "--no-env-file", "--no-install", "--bun"])
                        .arg(&self.executable);
                }
                match mode {
                    TypeScriptMode::Native => {
                        command.args(["--lsp", "--stdio"]);
                        json!({ "enableTelemetry": false, "runExternalCode": false })
                    }
                    TypeScriptMode::Classic(tsserver) => {
                        command.arg("--stdio");
                        let mut options = json!({ "disableAutomaticTypingAcquisition": true });
                        if let Some(path) = tsserver.as_deref().and_then(Path::to_str) {
                            options["tsserver"] = json!({ "path": path });
                        }
                        options
                    }
                }
            }
        };
        Ok(Project {
            _dir: dir,
            root_uri,
            uri,
            language_id: self.server.language_id(),
            command,
            settings,
        })
    }
}

fn is_native_typescript(executable: &Path) -> bool {
    npm_typescript_file(executable, "package.json")
        .and_then(|path| fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|package| semver::Version::parse(package["version"].as_str()?).ok())
        .is_some_and(|version| version.major >= 7)
}

fn npm_typescript_file(executable: &Path, file: &str) -> Option<PathBuf> {
    let bin = executable.parent()?;
    let modules = if bin.file_name()? == ".bin" {
        bin.parent()?.to_owned()
    } else {
        bin.join("node_modules")
    };
    let sibling = modules.join("typescript").join(file);
    if sibling.is_file() {
        return Some(sibling);
    }

    // Global npm bin entries may link into a prefix elsewhere (e.g. Homebrew).
    let canonical = executable.canonicalize().ok()?;
    canonical
        .ancestors()
        .skip(1)
        .filter(|dir| dir.file_name().is_some_and(|name| name == "node_modules"))
        .map(|modules| modules.join("typescript").join(file))
        .find(|path| path.is_file())
}

fn file_uri(path: &Path) -> Result<String> {
    Url::from_file_path(path)
        .map(String::from)
        .map_err(|()| anyhow!("Could not encode the analysis path as a file URI"))
}

fn installed_sysroot(rustc: &Path, root: &Path, search_path: &OsStr) -> Result<String> {
    let mut command = local_command(rustc, root, search_path);
    command
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["--print", "sysroot"]);
    let output = command
        .into_std()
        .output()
        .context("Could not locate the installed Rust sysroot")?;
    anyhow::ensure!(
        output.status.success(),
        "Could not locate the installed Rust sysroot"
    );
    let sysroot = std::str::from_utf8(&output.stdout)
        .context("The Rust sysroot is not a UTF-8 path")?
        .trim();
    anyhow::ensure!(
        Path::new(sysroot).is_absolute(),
        "The Rust sysroot path is not absolute"
    );
    Ok(sysroot.to_owned())
}

pub(super) struct Project {
    pub(super) _dir: TempDir,
    pub(super) root_uri: String,
    pub(super) uri: String,
    pub(super) language_id: &'static str,
    pub(super) command: Command,
    pub(super) settings: Value,
}
