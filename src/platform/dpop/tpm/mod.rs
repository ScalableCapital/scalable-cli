use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::PublicKey;

use super::DpopPublicJwk;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub(super) use windows::{NativeProvider, load};

// The small provider boundary lets ordinary CI verify key lifecycle and ES256
// encoding without pretending that a software signer tests a physical TPM.
pub(super) trait Provider {
    fn public_key(&mut self) -> Result<Option<Vec<u8>>>;
    fn generate_key(&mut self) -> Result<Vec<u8>>;
    fn sign(&self, input: &[u8]) -> Result<[u8; 64]>;
}

pub(super) struct TpmKey<P> {
    provider: P,
    public_jwk: DpopPublicJwk,
}

impl<P: Provider> TpmKey<P> {
    fn load(mut provider: P, create: bool) -> Result<Self> {
        let public_key = match provider.public_key()? {
            Some(public_key) => public_key,
            None if create => provider.generate_key()?,
            None => anyhow::bail!(super::session_key_relogin_message()),
        };
        anyhow::ensure!(
            public_key.len() == 65 && public_key[0] == 4,
            "Windows TPM returned an invalid uncompressed P-256 public key"
        );
        PublicKey::from_sec1_bytes(&public_key).context("Invalid Windows TPM P-256 point")?;
        let public_jwk = DpopPublicJwk {
            kty: "EC".to_string(),
            crv: "P-256".to_string(),
            x: URL_SAFE_NO_PAD.encode(&public_key[1..33]),
            y: URL_SAFE_NO_PAD.encode(&public_key[33..65]),
        };
        Ok(Self {
            provider,
            public_jwk,
        })
    }

    pub(super) fn public_jwk(&self) -> &DpopPublicJwk {
        &self.public_jwk
    }

    pub(super) fn sign_dpop_input(&self, input: &[u8]) -> Result<[u8; 64]> {
        self.provider
            .sign(input)
            .context("Failed signing DPoP proof with Windows TPM key")
    }
}

fn parse_public_blob(blob: &[u8]) -> Result<Vec<u8>> {
    // CNG BCRYPT_ECCKEY_BLOB, ECDSA public P-256 magic ("ECS1").
    anyhow::ensure!(
        blob.len() == 72
            && blob[..4] == 0x31534345_u32.to_le_bytes()
            && blob[4..8] == 32_u32.to_le_bytes(),
        "Windows TPM returned an invalid P-256 public key blob"
    );
    let mut point = Vec::with_capacity(65);
    point.push(4);
    point.extend_from_slice(&blob[8..]);
    Ok(point)
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{
        Signature, SigningKey, VerifyingKey,
        signature::{Signer, Verifier},
    };
    use std::cell::Cell;

    struct FakeProvider {
        key: SigningKey,
        exists: Cell<bool>,
        generations: Cell<usize>,
        fail_read: bool,
        fail_create: bool,
        fail_sign: bool,
        invalid_public_key: bool,
    }

    impl FakeProvider {
        fn new(exists: bool) -> Self {
            Self {
                key: SigningKey::from_slice(&[7; 32]).unwrap(),
                exists: Cell::new(exists),
                generations: Cell::new(0),
                fail_read: false,
                fail_create: false,
                fail_sign: false,
                invalid_public_key: false,
            }
        }
        fn point(&self) -> Vec<u8> {
            if self.invalid_public_key {
                vec![4; 65]
            } else {
                self.key
                    .verifying_key()
                    .to_sec1_point(false)
                    .as_bytes()
                    .to_vec()
            }
        }
    }

    impl Provider for &FakeProvider {
        fn public_key(&mut self) -> Result<Option<Vec<u8>>> {
            anyhow::ensure!(!self.fail_read, "TPM access failed");
            Ok(self.exists.get().then(|| self.point()))
        }
        fn generate_key(&mut self) -> Result<Vec<u8>> {
            self.generations.set(self.generations.get() + 1);
            anyhow::ensure!(!self.fail_create, "TPM key persistence failed");
            anyhow::ensure!(!self.exists.replace(true), "key must never be overwritten");
            Ok(self.point())
        }
        fn sign(&self, input: &[u8]) -> Result<[u8; 64]> {
            anyhow::ensure!(!self.fail_sign, "TPM signing failed");
            let signature: Signature = self.key.sign(input);
            Ok(signature.to_bytes().into())
        }
    }

    #[test]
    fn login_creates_once_and_existing_loads_reuse_key() {
        let provider = FakeProvider::new(false);
        let first = TpmKey::load(&provider, true).unwrap();
        let loaded = TpmKey::load(&provider, false).unwrap();
        let next_login = TpmKey::load(&provider, true).unwrap();
        assert_eq!(first.public_jwk(), loaded.public_jwk());
        assert_eq!(first.public_jwk(), next_login.public_jwk());
        assert_eq!(provider.generations.get(), 1);
    }

    #[test]
    fn authenticated_load_never_creates_a_missing_key() {
        let provider = FakeProvider::new(false);
        let error = TpmKey::load(&provider, false).err().unwrap();
        assert!(format!("{error:#}").contains(&super::super::session_key_relogin_message()));
        assert_eq!(provider.generations.get(), 0);
    }

    #[test]
    fn errors_and_invalid_public_keys_do_not_replace_keys() {
        for provider in [
            FakeProvider {
                fail_read: true,
                ..FakeProvider::new(false)
            },
            FakeProvider {
                invalid_public_key: true,
                ..FakeProvider::new(true)
            },
        ] {
            assert!(TpmKey::load(&provider, true).is_err());
            assert_eq!(provider.generations.get(), 0);
        }
        let provider = FakeProvider {
            fail_create: true,
            ..FakeProvider::new(false)
        };
        assert!(TpmKey::load(&provider, true).is_err());
        assert!(!provider.exists.get());
    }

    #[test]
    fn signature_is_raw_es256_over_original_input() {
        let provider = FakeProvider::new(true);
        let key = TpmKey::load(&provider, false).unwrap();
        let jwk = key.public_jwk();
        let mut point = vec![4];
        point.extend(URL_SAFE_NO_PAD.decode(&jwk.x).unwrap());
        point.extend(URL_SAFE_NO_PAD.decode(&jwk.y).unwrap());
        let verifying_key = VerifyingKey::from_sec1_bytes(&point).unwrap();
        let input = b"encoded-header.encoded-payload";
        let signature = Signature::from_slice(&key.sign_dpop_input(input).unwrap()).unwrap();
        verifying_key.verify(input, &signature).unwrap();
        assert!(verifying_key.verify(b"changed", &signature).is_err());
    }

    #[test]
    fn cng_public_blob_requires_p256_ecdsa_magic_and_exact_size() {
        let provider = FakeProvider::new(true);
        let point = provider.point();
        let mut blob = 0x31534345_u32.to_le_bytes().to_vec();
        blob.extend(32_u32.to_le_bytes());
        blob.extend(&point[1..]);
        assert_eq!(parse_public_blob(&blob).unwrap(), point);
        for length in [0, 7, 71, 73] {
            let mut invalid = blob.clone();
            invalid.resize(length, 0);
            assert!(parse_public_blob(&invalid).is_err());
        }
        for offset in [0, 4] {
            let mut invalid = blob.clone();
            invalid[offset] ^= 1;
            assert!(parse_public_blob(&invalid).is_err());
        }
    }

    #[test]
    fn signing_failure_is_propagated() {
        let provider = FakeProvider {
            fail_sign: true,
            ..FakeProvider::new(true)
        };
        let key = TpmKey::load(&provider, false).unwrap();
        assert!(key.sign_dpop_input(b"input").is_err());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn configured_tpm_backend_fails_explicitly_on_other_platforms() {
        let options = super::super::DpopRuntimeOptions {
            key_backend: crate::config::DpopKeyBackend::Tpm,
            pkcs11: None,
        };
        for result in [
            super::super::DpopKeyMaterial::load_existing_for_options(&options),
            super::super::DpopKeyMaterial::load_or_create_for_options(&options),
        ] {
            assert!(format!("{:#}", result.err().unwrap()).contains("only supported on Windows"));
        }
    }
}
