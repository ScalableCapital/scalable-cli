use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use p256::ecdsa::SigningKey;
use p256::elliptic_curve::Generate;

use super::{DpopKeyMaterial, software::decode_private_scalar};
use crate::session::SecretStore;

const KEY_ACCOUNT: &str = "auth-signing-key-v1";

#[cfg(target_os = "windows")]
pub(super) fn load(create: bool) -> Result<DpopKeyMaterial> {
    // Serialize read/create/write so simultaneous first logins cannot replace
    // one another's key. Never create a key when loading an existing session.
    let _lock = crate::platform::state_lock::acquire("auth-signing-key.lock", "signing key")?;
    load_in_store(&crate::session::KeyringStore, create).context(
        "Failed loading Windows Credential Manager DPoP key. If changing signing_key_backend, log in again; explicit file storage requires signing_key_backend = \"file\"",
    )
}

fn load_in_store(store: &impl SecretStore, create: bool) -> Result<DpopKeyMaterial> {
    if let Some(encoded) = store.get(KEY_ACCOUNT)? {
        let bytes = decode_private_scalar(&encoded).context("Invalid stored DPoP key")?;
        return DpopKeyMaterial::from_private_scalar_bytes(bytes);
    }
    anyhow::ensure!(create, "No DPoP key in Credential Manager. Run login again");
    let bytes: [u8; 32] = SigningKey::generate().to_bytes().into();
    store.set(KEY_ACCOUNT, &URL_SAFE_NO_PAD.encode(bytes))?;
    // Return only after persistence succeeds. A failed vault write must not
    // leave a session bound to an ephemeral key.
    DpopKeyMaterial::from_private_scalar_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Store {
        value: RefCell<Option<String>>,
        fail_write: bool,
        fail_read: bool,
    }

    impl SecretStore for Store {
        fn get(&self, key: &str) -> Result<Option<String>> {
            assert_eq!(key, KEY_ACCOUNT);
            anyhow::ensure!(!self.fail_read, "vault unavailable");
            Ok(self.value.borrow().clone())
        }
        fn set(&self, key: &str, value: &str) -> Result<()> {
            assert_eq!(key, KEY_ACCOUNT);
            anyhow::ensure!(!self.fail_write, "vault write failed");
            *self.value.borrow_mut() = Some(value.to_string());
            Ok(())
        }
        fn delete(&self, _key: &str) -> Result<()> {
            unreachable!("signing keys are retained for subsequent logins")
        }
    }

    #[test]
    fn persisted_key_is_reused_and_can_sign() {
        let store = Store::default();
        let first = load_in_store(&store, true).expect("create key");
        let reloaded = load_in_store(&store, false).expect("load key");
        let next_login = load_in_store(&store, true).expect("reuse key");
        assert_eq!(
            first.jwk_thumbprint().unwrap(),
            reloaded.jwk_thumbprint().unwrap()
        );
        assert_eq!(
            first.jwk_thumbprint().unwrap(),
            next_login.jwk_thumbprint().unwrap()
        );
        assert!(
            reloaded
                .proof_for_request("GET", "https://example.com", None, None)
                .is_ok()
        );
        assert_eq!(store.value.borrow().as_ref().unwrap().len(), 43);
    }

    #[test]
    fn missing_existing_key_requires_login() {
        let store = Store::default();
        assert!(load_in_store(&store, false).is_err());
        assert!(store.value.borrow().is_none());
    }

    #[test]
    fn invalid_key_is_never_replaced() {
        for value in ["invalid-key", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"] {
            let store = Store {
                value: RefCell::new(Some(value.to_string())),
                ..Store::default()
            };
            assert!(load_in_store(&store, true).is_err());
            assert_eq!(store.value.borrow().as_deref(), Some(value));
        }
    }

    #[test]
    fn vault_errors_do_not_return_an_ephemeral_key() {
        for store in [
            Store {
                fail_write: true,
                ..Store::default()
            },
            Store {
                fail_read: true,
                ..Store::default()
            },
        ] {
            assert!(load_in_store(&store, true).is_err());
            assert!(store.value.borrow().is_none());
        }
    }
}
