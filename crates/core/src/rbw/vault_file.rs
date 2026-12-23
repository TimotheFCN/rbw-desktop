//! Where rbw keeps the local copy of an account's vault, to finish what
//! `rbw purge` leaves behind. rbw writes the copy whole beside the old one,
//! then moves it into place; an agent that is told to stop in between, as
//! by a sign-out during a sync, never moves it, and before rbw-ng 1.23,
//! `purge` deletes only the file in place. What stays holds the login and
//! the whole vault.

use std::path::{Path, PathBuf};

use crate::{AccountId, Error, Result};

/// The file of the account's vault, given its server as rbw's configuration
/// has it. The same as rbw's own `dirs::db_file`.
pub fn vault_file(account: &AccountId, base_url: Option<&str>, email: &str) -> Result<PathBuf> {
    let folder = if account.is_default() {
        "rbw".to_string()
    } else {
        format!("rbw-{}", account.profile())
    };
    let dirs = directories::ProjectDirs::from("", "", &folder)
        .ok_or_else(|| Error::Other("this system has no home folder".into()))?;
    Ok(dirs.cache_dir().join(name(base_url, email)))
}

fn name(base_url: Option<&str>, email: &str) -> String {
    let mut server = String::new();
    for byte in base_url.unwrap_or("default").bytes() {
        match byte {
            b'/' | b'%' | b':' | 0..=0x1f | 0x7f.. => server.push_str(&format!("%{byte:02X}")),
            _ => server.push(byte.into()),
        }
    }
    format!("{server}:{email}.json")
}

/// Deletes the copies of `vault` that never moved into place, and no other
/// account's: each is named after the whole file it was for, the agent's
/// process and a count. It goes on past one it can't delete, and then says
/// so.
pub fn remove_unfinished(vault: &Path) -> Result<()> {
    let (Some(dir), Some(name)) = (vault.parent(), vault.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(());
    };
    let kept = |error: std::io::Error| {
        Err(Error::VaultNotDeleted(format!(
            "{}: {error}",
            dir.display()
        )))
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return kept(error),
    };
    let mut result = Ok(());
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => {
                result = kept(error);
                continue;
            }
        };
        let unfinished = path
            .file_name()
            .and_then(|file| file.to_str())
            .is_some_and(|file| is_unfinished(file, name));
        if !unfinished {
            continue;
        }
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                result = kept(error);
            }
            _ => {}
        }
    }
    result
}

/// Whether `file` is `vault`, a dot, a process, a dot, a count and `.tmp`.
fn is_unfinished(file: &str, vault: &str) -> bool {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    file.strip_prefix(vault)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(process, count)| number(process) && number(count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_file_as_rbw_does() {
        assert_eq!(name(None, "a@example.com"), "default:a@example.com.json");
        assert_eq!(
            name(Some("https://vault.example.com:8443/a%b"), "a@example.com"),
            "https%3A%2F%2Fvault.example.com%3A8443%2Fa%25b:a@example.com.json"
        );
        assert_eq!(
            name(Some("https://é"), "a@b"),
            "https%3A%2F%2F%C3%A9:a@b.json"
        );
        let work = vault_file(&AccountId::new("work"), None, "a@example.com").unwrap();
        assert!(work.ends_with(if cfg!(target_os = "macos") {
            "Library/Caches/rbw-work/default:a@example.com.json"
        } else {
            "rbw-work/default:a@example.com.json"
        }));
    }

    #[test]
    fn deletes_only_this_vaults_unfinished_copies() {
        let dir = std::env::temp_dir().join(format!("rbw-desktop-vault-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let vault = dir.join(name(None, "a@example.com"));
        assert_eq!(remove_unfinished(&vault), Ok(()));
        let own = [
            "default:a@example.com.json.12.0.tmp",
            "default:a@example.com.json.4194304.17.tmp",
        ];
        let others = [
            // the vault itself is for rbw to delete
            "default:a@example.com.json",
            // addresses that start or end with this one, and one that is
            // the start of it
            "default:a@example.com.au.json.12.0.tmp",
            "default:aa@example.com.json.12.0.tmp",
            "default:a@example.co.json.12.0.tmp",
            // an address that goes on as the name of a copy does
            "default:a@example.com.json.12.0.json",
            "default:a@example.com.json.12.0.json.12.0.tmp",
            // the same address on another server
            "https%3A%2F%2Fexample.com:a@example.com.json.12.0.tmp",
            "default:a@example.com.json.tmp",
            "default:a@example.com.json.12.tmp",
            "default:a@example.com.json.12.0.tmp.bak",
        ];
        for file in own.iter().chain(&others) {
            std::fs::write(dir.join(file), "vault").unwrap();
        }
        assert_eq!(remove_unfinished(&vault), Ok(()));
        for file in own {
            assert!(!dir.join(file).exists(), "{file}");
        }
        for file in others {
            assert!(dir.join(file).exists(), "{file}");
        }

        // one that can't be deleted, as a folder can't, is told of, and the
        // others still go
        std::fs::create_dir(dir.join(own[0])).unwrap();
        std::fs::write(dir.join(own[1]), "vault").unwrap();
        assert!(matches!(
            remove_unfinished(&vault),
            Err(Error::VaultNotDeleted(_))
        ));
        assert!(!dir.join(own[1]).exists());
        std::fs::remove_dir_all(&dir).unwrap();
        // without the folder there is nothing to delete
        assert_eq!(remove_unfinished(&vault), Ok(()));
    }
}
