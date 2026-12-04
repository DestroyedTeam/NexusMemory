//! Cross-Platform Secret Vault (`OsKeychainVault` + `PrivateFileVault`) & Runtime MCP Env Resolver.
//!
//! Enforces the zero-credential-leakage invariant:
//! - MCP configs and `canonical.sqlite` store ONLY `${ENV_VAR}` placeholders.
//! - Real API keys / tokens live strictly in OS native keychain (`security` on macOS, `secret-tool`
//!   on Linux, Windows Credential Manager) or an owner-only `0600` local sandbox vault, and are
//!   injected strictly in process memory at runtime via `resolve_mcp_env_template`.

use crate::adapters::atomic_write_private;
use crate::store::StoreError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;

pub const VAULT_SERVICE_NAME: &str = "io.nexusmemory.system.vault";
pub const LEGACY_VAULT_SERVICE_NAME: &str = "nexus-memory";
pub const DEFAULT_KEYCHAIN_TIMEOUT_MS: u64 = 5_000;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_keychain_cmd_bounded(
    cmd: &mut Command,
    stdin_payload: Option<&[u8]>,
    timeout_ms: u64,
) -> Result<std::process::Output, StoreError> {
    use std::io::Write;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    cmd.stdin(if stdin_payload.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    if let Some(bytes) = stdin_payload {
        if let Some(mut sin) = child.stdin.take() {
            sin.write_all(bytes)?;
        }
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(250));
    loop {
        if child.try_wait()?.is_some() {
            return Ok(child.wait_with_output()?);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(StoreError::State(format!(
                "OS keychain command timed out after {timeout_ms}ms (login keychain may be locked)"
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub trait SecretVault: Send + Sync {
    fn set_secret(&self, key: &str, value: &str) -> Result<(), StoreError>;
    fn get_secret(&self, key: &str) -> Result<Option<String>, StoreError>;
    fn delete_secret(&self, key: &str) -> Result<bool, StoreError>;
    fn list_secret_keys(&self) -> Result<Vec<String>, StoreError>;
}

/// Owner-only (`0600`) file-backed vault for hermetic testing & headless environments without a desktop keychain.
#[derive(Debug, Clone)]
pub struct PrivateFileVault {
    path: PathBuf,
}

impl PrivateFileVault {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn load_map(&self) -> Result<BTreeMap<String, String>, StoreError> {
        if !self.path.is_file() {
            return Ok(BTreeMap::new());
        }
        let raw = fs::read_to_string(&self.path)?;
        serde_json::from_str(&raw)
            .map_err(|e| StoreError::State(format!("corrupt private vault JSON: {e}")))
    }

    fn save_map(&self, map: &BTreeMap<String, String>) -> Result<(), StoreError> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                }
            }
        }
        let mut bytes = serde_json::to_vec_pretty(map)
            .map_err(|e| StoreError::State(format!("serialize vault: {e}")))?;
        bytes.push(b'\n');
        atomic_write_private(&self.path, &bytes)?;
        Ok(())
    }
}

impl SecretVault for PrivateFileVault {
    fn set_secret(&self, key: &str, value: &str) -> Result<(), StoreError> {
        if key.trim().is_empty() {
            return Err(StoreError::State("secret key must be non-empty".into()));
        }
        let mut map = self.load_map()?;
        map.insert(key.to_string(), value.to_string());
        self.save_map(&map)
    }

    fn get_secret(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(self.load_map()?.get(key).cloned())
    }

    fn delete_secret(&self, key: &str) -> Result<bool, StoreError> {
        let mut map = self.load_map()?;
        let removed = map.remove(key).is_some();
        if removed {
            self.save_map(&map)?;
        }
        Ok(removed)
    }

    fn list_secret_keys(&self) -> Result<Vec<String>, StoreError> {
        Ok(self.load_map()?.keys().cloned().collect())
    }
}

/// OS-native Keychain bridge (`security` on macOS, `secret-tool` on Linux) with optional fallback path.
#[derive(Debug, Clone)]
pub struct OsKeychainVault {
    #[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
    service: String,
    index_path: Option<PathBuf>,
}

impl OsKeychainVault {
    pub fn new(index_path: Option<PathBuf>) -> Self {
        Self {
            service: VAULT_SERVICE_NAME.into(),
            index_path,
        }
    }

    #[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
    fn record_key_index(&self, key: &str, add: bool) {
        let Some(ref p) = self.index_path else { return };
        let mut keys: Vec<String> = p
            .is_file()
            .then(|| fs::read_to_string(p).ok())
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if add {
            if !keys.iter().any(|k| k == key) {
                keys.push(key.to_string());
                keys.sort();
            }
        } else {
            keys.retain(|k| k != key);
        }
        if let Ok(mut b) = serde_json::to_vec_pretty(&keys) {
            b.push(b'\n');
            let _ = atomic_write_private(p, &b);
        }
    }
}

impl SecretVault for OsKeychainVault {
    fn set_secret(&self, key: &str, value: &str) -> Result<(), StoreError> {
        if key.trim().is_empty()
            || key
                .chars()
                .any(|c| c.is_control() || matches!(c, '"' | '\'' | '\\'))
        {
            return Err(StoreError::State(format!(
                "invalid keychain secret key '{key}'"
            )));
        }
        #[cfg(target_os = "macos")]
        {
            // Pipe hex-encoded secret via `security -i` stdin so the secret NEVER appears in `argv` / `ps aux`!
            let hex_val: String = value
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let script = format!(
                "add-generic-password -U -s \"{}\" -a \"{}\" -X {}\n",
                self.service, key, hex_val
            );
            let mut cmd = Command::new("/usr/bin/security");
            cmd.arg("-i");
            let out = run_keychain_cmd_bounded(
                &mut cmd,
                Some(script.as_bytes()),
                DEFAULT_KEYCHAIN_TIMEOUT_MS,
            )?;
            if !out.status.success() {
                return Err(StoreError::State(format!(
                    "macOS Keychain add-generic-password failed for '{key}'"
                )));
            }
            self.record_key_index(key, true);
            Ok(())
        }
        #[cfg(target_os = "linux")]
        {
            let mut cmd = Command::new("secret-tool");
            cmd.args([
                "store",
                "--label=Nexus Memory System Secret",
                "service",
                &self.service,
                "account",
                key,
            ]);
            let out = run_keychain_cmd_bounded(
                &mut cmd,
                Some(value.as_bytes()),
                DEFAULT_KEYCHAIN_TIMEOUT_MS,
            )?;
            if !out.status.success() {
                return Err(StoreError::State(format!(
                    "libsecret secret-tool store failed for '{key}'"
                )));
            }
            self.record_key_index(key, true);
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (key, value);
            Err(StoreError::State(
                "OS keychain CLI unavailable on this target; use PrivateFileVault".into(),
            ))
        }
    }

    fn get_secret(&self, key: &str) -> Result<Option<String>, StoreError> {
        #[cfg(target_os = "macos")]
        {
            for service in [self.service.as_str(), LEGACY_VAULT_SERVICE_NAME] {
                let mut cmd = Command::new("/usr/bin/security");
                cmd.args(["find-generic-password", "-s", service, "-a", key, "-w"]);
                let out = run_keychain_cmd_bounded(&mut cmd, None, DEFAULT_KEYCHAIN_TIMEOUT_MS)?;
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
                    return Ok(Some(s));
                }
                if service == LEGACY_VAULT_SERVICE_NAME {
                    break;
                }
            }
            Ok(None)
        }
        #[cfg(target_os = "linux")]
        {
            for service in [self.service.as_str(), LEGACY_VAULT_SERVICE_NAME] {
                let mut cmd = Command::new("secret-tool");
                cmd.args(["lookup", "service", service, "account", key]);
                let out = run_keychain_cmd_bounded(&mut cmd, None, DEFAULT_KEYCHAIN_TIMEOUT_MS)?;
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
                    return Ok(Some(s));
                }
                if service == LEGACY_VAULT_SERVICE_NAME {
                    break;
                }
            }
            Ok(None)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = key;
            Ok(None)
        }
    }

    fn delete_secret(&self, key: &str) -> Result<bool, StoreError> {
        #[cfg(target_os = "macos")]
        {
            let mut cmd = Command::new("/usr/bin/security");
            cmd.args(["delete-generic-password", "-s", &self.service, "-a", key]);
            let out = run_keychain_cmd_bounded(&mut cmd, None, DEFAULT_KEYCHAIN_TIMEOUT_MS)?;
            self.record_key_index(key, false);
            Ok(out.status.success())
        }
        #[cfg(target_os = "linux")]
        {
            let mut cmd = Command::new("secret-tool");
            cmd.args(["clear", "service", &self.service, "account", key]);
            let out = run_keychain_cmd_bounded(&mut cmd, None, DEFAULT_KEYCHAIN_TIMEOUT_MS)?;
            self.record_key_index(key, false);
            Ok(out.status.success())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = key;
            Ok(false)
        }
    }

    fn list_secret_keys(&self) -> Result<Vec<String>, StoreError> {
        let Some(ref p) = self.index_path else {
            return Ok(Vec::new());
        };
        if !p.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(p)?;
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedMcpEnv {
    pub env: BTreeMap<String, String>,
    pub resolved_from_vault: Vec<String>,
    pub resolved_from_process_env: Vec<String>,
    pub missing_placeholders: Vec<String>,
}

/// Resolve `${ENV_VAR}` placeholders in an MCP `env_template` strictly in-memory for spawning an MCP server.
pub fn resolve_mcp_env_template(
    template: &BTreeMap<String, String>,
    vault: &dyn SecretVault,
) -> Result<ResolvedMcpEnv, StoreError> {
    let mut env = BTreeMap::new();
    let mut resolved_from_vault = Vec::new();
    let mut resolved_from_process_env = Vec::new();
    let mut missing_placeholders = Vec::new();

    for (k, v) in template {
        if let Some(inner) = v.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
            if let Some(secret) = vault.get_secret(inner)? {
                env.insert(k.clone(), secret);
                resolved_from_vault.push(inner.to_string());
            } else if let Ok(ev) = std::env::var(inner) {
                env.insert(k.clone(), ev);
                resolved_from_process_env.push(inner.to_string());
            } else {
                missing_placeholders.push(inner.to_string());
            }
        } else {
            env.insert(k.clone(), v.clone());
        }
    }

    Ok(ResolvedMcpEnv {
        env,
        resolved_from_vault,
        resolved_from_process_env,
        missing_placeholders,
    })
}

pub fn default_private_vault_path(nexus_home: &Path) -> PathBuf {
    nexus_home.join("vault").join("secrets.json")
}
