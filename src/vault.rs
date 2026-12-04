use crate::app::App;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use rand::RngCore;
use serde_json::json;
use std::path::Path;

const B: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const LOST: &str = "Stored API keys can not be decrypted. Start once with APOLLO_OFFICE_VAULT_RESET=1 to begin with a new vault, then enter the keys again.";

fn inst(dd: &Path) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(dd.display().to_string().as_bytes())[..8])
}

fn fresh() -> [u8; 32] {
    let mut k = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut k);
    k
}

pub fn key(dd: &Path, has: bool) -> Result<[u8; 32], String> {
    let f = dd.join("vault.key");
    let nofile = std::env::var("APOLLO_OFFICE_VAULT")
        .map(|v| v == "file")
        .unwrap_or(false);
    let reset = std::env::var("APOLLO_OFFICE_VAULT_RESET")
        .map(|v| v == "1")
        .unwrap_or(false);
    if let Ok(s) = std::fs::read_to_string(&f) {
        return B
            .decode(s.trim())
            .ok()
            .filter(|b| b.len() == 32)
            .map(|b| b.try_into().unwrap())
            .ok_or_else(|| format!("{} is broken. {LOST}", f.display()));
    }
    #[cfg(any(windows, target_os = "macos"))]
    if !nofile {
        let e =
            keyring::Entry::new("ApolloOffice", &inst(dd)).map_err(|e| format!("keychain: {e}"))?;
        match e.get_password() {
            Ok(s) => {
                if let Some(b) = B.decode(s.trim()).ok().filter(|b| b.len() == 32) {
                    return Ok(b.try_into().unwrap());
                }
                if !reset {
                    return Err(format!("the vault key in the keychain is broken. {LOST}"));
                }
            }
            Err(keyring::Error::NoEntry) => {
                if has && !reset {
                    return Err(format!("the vault key is missing from the keychain. {LOST}"));
                }
            }
            Err(x) => return Err(format!("the keychain could not be read ({x}). Unlock it or allow ApolloOffice access, then try again.")),
        }
        let k = fresh();
        if e.set_password(&B.encode(k)).is_ok()
            && e.get_password()
                .ok()
                .and_then(|s| B.decode(s.trim()).ok())
                .as_deref()
                == Some(&k[..])
        {
            return Ok(k);
        }
    }
    let _ = (nofile, inst(dd));
    if has && !reset {
        return Err(format!("{} is missing. {LOST}", f.display()));
    }
    let k = fresh();
    std::fs::write(&f, B.encode(k)).map_err(|e| e.to_string())?;
    tight(&f);
    Ok(k)
}

pub fn tight(f: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        let u = std::env::var("USERNAME").unwrap_or_default();
        if !u.is_empty() {
            let _ = std::process::Command::new("icacls")
                .arg(f)
                .args(["/inheritance:r", "/grant:r"])
                .arg(format!("{u}:F"))
                .output();
        }
    }
}

pub fn enc(k: &[u8; 32], p: &str) -> Vec<u8> {
    let c = Aes256Gcm::new_from_slice(k).unwrap();
    let n: [u8; 12] = rand::random();
    let mut o = n.to_vec();
    o.extend(c.encrypt(Nonce::from_slice(&n), p.as_bytes()).unwrap());
    o
}

pub fn dec(k: &[u8; 32], b: &[u8]) -> Option<String> {
    if b.len() < 13 {
        return None;
    }
    let c = Aes256Gcm::new_from_slice(k).ok()?;
    let p = c.decrypt(Nonce::from_slice(&b[..12]), &b[12..]).ok()?;
    String::from_utf8(p).ok()
}

fn vk(a: &App) -> Result<[u8; 32], String> {
    let mut g = a.vk.lock().unwrap();
    if let Some(k) = *g {
        return Ok(k);
    }
    let has =
        a.db.try_n("select count(*) from kv where k like 'sec:%'", crate::pa![])
            .map(|count| count > 0)
            .map_err(|error| {
                eprintln!("vault credential inventory failed: {error}");
                "credential vault is unavailable".to_string()
            })?;
    let k = key(&a.dd, has)?;
    *g = Some(k);
    Ok(k)
}

pub fn get(a: &App, n: &str) -> Result<String, String> {
    let v = a.db.try_kg(&format!("sec:{n}")).map_err(|error| {
        eprintln!("vault credential read failed: {error}");
        "credential vault is unavailable".to_string()
    })?;
    let Some(v) = v else {
        return Ok(String::new());
    };
    let Some(s) = v.as_str() else {
        return Err(LOST.to_string());
    };
    let b = B.decode(s).map_err(|_| LOST.to_string())?;
    dec(&vk(a)?, &b).ok_or_else(|| LOST.to_string())
}

pub fn put(a: &App, n: &str, v: &str) -> Result<(), String> {
    let key = format!("sec:{n}");
    if v.is_empty() {
        return a.db.try_kd(&key).map_err(|error| {
            eprintln!("vault credential removal failed: {error}");
            "provider credential could not be removed".to_string()
        });
    }
    let k = vk(a)?;
    a.db.try_ks(&key, &json!(B.encode(enc(&k, v))))
        .map_err(|error| {
            eprintln!("vault credential save failed: {error}");
            "provider credential could not be saved".to_string()
        })
}

pub fn has(a: &App, n: &str) -> bool {
    a.db.kg(&format!("sec:{n}")).is_string()
}

#[cfg(test)]
mod t {
    use crate::app::App;
    use crate::db::Db;

    fn app() -> App {
        let app = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        *app.vk.lock().unwrap() = Some([7; 32]);
        app
    }

    struct TestDirectory(std::path::PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("apollo-vault-{}", rand::random::<u64>()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rt() {
        let k = [7u8; 32];
        let e = super::enc(&k, "sk-secret");
        assert_eq!(super::dec(&k, &e).unwrap(), "sk-secret");
        assert!(super::dec(&[8u8; 32], &e).is_none());
    }

    #[test]
    fn ignored_secret_insert_returns_error_without_creating_secret() {
        let app = app();
        app.db
            .0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_secret_insert before insert on kv
                 when new.k='sec:anthropic'
                 begin select raise(ignore); end;",
            )
            .unwrap();

        assert_eq!(
            super::put(&app, "anthropic", "new-secret").unwrap_err(),
            "provider credential could not be saved"
        );
        assert!(app.db.kg("sec:anthropic").is_null());
    }

    #[test]
    fn ignored_secret_update_returns_error_and_preserves_previous_secret() {
        let app = app();
        super::put(&app, "anthropic", "old-secret").unwrap();
        let previous = app.db.kg("sec:anthropic");
        app.db
            .0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_secret_update before update on kv
                 when old.k='sec:anthropic'
                 begin select raise(ignore); end;",
            )
            .unwrap();

        assert_eq!(
            super::put(&app, "anthropic", "new-secret").unwrap_err(),
            "provider credential could not be saved"
        );
        assert_eq!(app.db.kg("sec:anthropic"), previous);
        assert_eq!(super::get(&app, "anthropic").unwrap(), "old-secret");
    }

    #[test]
    fn ignored_secret_delete_returns_error_and_preserves_previous_secret() {
        let app = app();
        super::put(&app, "anthropic", "old-secret").unwrap();
        let previous = app.db.kg("sec:anthropic");
        app.db
            .0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_secret_delete before delete on kv
                 when old.k='sec:anthropic'
                 begin select raise(ignore); end;",
            )
            .unwrap();

        assert_eq!(
            super::put(&app, "anthropic", "").unwrap_err(),
            "provider credential could not be removed"
        );
        assert_eq!(app.db.kg("sec:anthropic"), previous);
        assert_eq!(super::get(&app, "anthropic").unwrap(), "old-secret");
    }

    #[test]
    fn database_inventory_failure_does_not_create_a_new_vault_key() {
        let directory = TestDirectory::new();
        let app = App::new(Db::mem(), directory.0.clone(), 1, "x".into());
        app.db
            .0
            .lock()
            .unwrap()
            .execute_batch("drop table kv")
            .unwrap();

        assert_eq!(
            super::vk(&app).unwrap_err(),
            "credential vault is unavailable"
        );
        assert!(app.vk.lock().unwrap().is_none());
        assert!(!directory.0.join("vault.key").exists());
    }
    #[test]
    fn malformed_vault_record_is_not_missing_credential() {
        let app = app();
        app.db.run(
            "insert into kv(k,v) values(?,?)",
            crate::pa!["sec:anthropic".to_string(), "not-json".to_string()],
        );

        assert_eq!(
            super::get(&app, "anthropic").unwrap_err(),
            "credential vault is unavailable"
        );
    }
    #[test]
    fn secret_put_and_delete_are_readable_and_idempotent() {
        let app = app();
        super::put(&app, "anthropic", "sk-secret").unwrap();
        assert_eq!(super::get(&app, "anthropic").unwrap(), "sk-secret");
        super::put(&app, "anthropic", "").unwrap();
        assert_eq!(super::get(&app, "anthropic").unwrap(), "");
        super::put(&app, "anthropic", "").unwrap();
    }
    #[test]
    fn database_read_failure_is_not_missing_credential() {
        let app = app();
        app.db
            .0
            .lock()
            .unwrap()
            .execute_batch("drop table kv")
            .unwrap();

        assert_eq!(
            super::get(&app, "anthropic").unwrap_err(),
            "credential vault is unavailable"
        );
    }
}
