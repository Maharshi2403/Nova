//! Keys never enter profile JSON, CLI argv, normal output or coder environments.
pub trait CredentialVault {
    fn put(&self, account: &str, secret: &str) -> Result<(), String>;
    fn get(&self, account: &str) -> Result<String, String>;
    fn delete(&self, account: &str) -> Result<(), String>;
}
pub struct NativeVault;

#[cfg(any(target_os = "macos", windows))]
const SERVICE: &str = "dev.nova.providers";

/// Keychain reads go through Apple's signed `/usr/bin/security` rather than this binary.
/// A Keychain item's access list names the programs that may read it without asking, and
/// an unsigned `nova` counts as a new program after every rebuild, so reading it directly
/// asked for the login password on every start. `security` never changes, so one
/// "Always Allow" lasts. The cost: any program running as this user may then read Nova's
/// keys through `security` without a prompt. The key travels on the child's stdout only,
/// never in argv.
#[cfg(target_os = "macos")]
mod macos {
    use std::process::{Command, Stdio};

    const SECURITY: &str = "/usr/bin/security";
    /// errSecItemNotFound, as `security` reports it.
    const NOT_FOUND: i32 = 44;

    pub fn get(account: &str) -> Result<String, String> {
        let output = Command::new(SECURITY)
            .args([
                "find-generic-password",
                "-s",
                super::SERVICE,
                "-a",
                account,
                "-w",
            ])
            .env_clear()
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|_| "native credential store is unavailable")?;
        if output.status.code() == Some(NOT_FOUND) {
            return Err("provider key is missing from the credential store".into());
        }
        if !output.status.success() {
            return Err("provider key is missing or credential store is locked".into());
        }
        let mut key =
            String::from_utf8(output.stdout).map_err(|_| "stored provider key is not text")?;
        if key.ends_with('\n') {
            key.pop();
        }
        Ok(key)
    }
}

#[cfg(any(target_os = "macos", windows))]
impl CredentialVault for NativeVault {
    fn put(&self, account: &str, secret: &str) -> Result<(), String> {
        keyring::Entry::new(SERVICE, account)
            .and_then(|entry| entry.set_password(secret))
            .map_err(|_| "native credential store is unavailable or locked".into())
    }
    #[cfg(target_os = "macos")]
    fn get(&self, account: &str) -> Result<String, String> {
        macos::get(account)
    }
    #[cfg(windows)]
    fn get(&self, account: &str) -> Result<String, String> {
        keyring::Entry::new(SERVICE, account)
            .and_then(|entry| entry.get_password())
            .map_err(|_| "provider key is missing or credential store is locked".into())
    }
    fn delete(&self, account: &str) -> Result<(), String> {
        match keyring::Entry::new(SERVICE, account).and_then(|entry| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err("could not remove provider key from credential store".into()),
        }
    }
}
#[cfg(not(any(target_os = "macos", windows)))]
impl CredentialVault for NativeVault {
    fn put(&self, _: &str, _: &str) -> Result<(), String> {
        Err("native vault is not configured on this platform; use --key-env instead".into())
    }
    fn get(&self, _: &str) -> Result<String, String> {
        Err("native vault is not configured on this platform; use --key-env instead".into())
    }
    fn delete(&self, _: &str) -> Result<(), String> {
        Err("native vault is not configured on this platform".into())
    }
}
