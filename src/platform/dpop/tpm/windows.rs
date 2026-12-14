use std::ptr::null;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::NTE_BAD_KEYSET;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_P256_ALGORITHM, MS_PLATFORM_CRYPTO_PROVIDER,
    NCRYPT_ALLOW_SIGNING_FLAG, NCRYPT_EXPORT_POLICY_PROPERTY, NCRYPT_IMPL_HARDWARE_FLAG,
    NCRYPT_IMPL_SOFTWARE_FLAG, NCRYPT_IMPL_TYPE_PROPERTY, NCRYPT_KEY_USAGE_PROPERTY,
    NCRYPT_SILENT_FLAG, NCryptCreatePersistedKey, NCryptExportKey, NCryptFinalizeKey,
    NCryptFreeObject, NCryptGetProperty, NCryptOpenKey, NCryptOpenStorageProvider,
    NCryptSetProperty, NCryptSignHash,
};

use super::{Provider, TpmKey, parse_public_blob};

const KEY_NAME: &str = "scalable-cli-auth-signing-key-tpm-v1";

// Both provider and key handles are owned, with the same CNG release function.
struct Handle(usize);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is returned by a successful NCrypt call, owned by
        // this wrapper, and never released or transferred elsewhere.
        unsafe { NCryptFreeObject(self.0) };
    }
}

pub(crate) struct NativeProvider {
    provider: Handle,
    key: Option<Handle>,
    name: Vec<u16>,
}

impl NativeProvider {
    fn open(name: &str) -> Result<Self> {
        let mut raw = 0;
        // SAFETY: output points to writable storage and the provider name is a
        // static NUL-terminated UTF-16 string. Default scope is the current user.
        check(
            unsafe { NCryptOpenStorageProvider(&mut raw, MS_PLATFORM_CRYPTO_PROVIDER, 0) },
            "open TPM provider",
        )?;
        let provider = Handle(raw);
        let implementation = property_u32(&provider, NCRYPT_IMPL_TYPE_PROPERTY)?;
        ensure!(
            implementation & NCRYPT_IMPL_HARDWARE_FLAG != 0
                && implementation & NCRYPT_IMPL_SOFTWARE_FLAG == 0,
            "Windows TPM signing requires a hardware crypto provider"
        );
        Ok(Self {
            provider,
            key: None,
            name: name.encode_utf16().chain(Some(0)).collect(),
        })
    }

    fn accept_key(&mut self, key: Handle) -> Result<Vec<u8>> {
        ensure!(
            property_u32(&key, NCRYPT_EXPORT_POLICY_PROPERTY)? == 0,
            "Windows TPM signing key must be non-exportable"
        );
        ensure!(
            property_u32(&key, NCRYPT_KEY_USAGE_PROPERTY)? == NCRYPT_ALLOW_SIGNING_FLAG,
            "Windows TPM key must allow signing only"
        );
        let public_key = export_public_key(&key)?;
        self.key = Some(key);
        Ok(public_key)
    }
}

impl Provider for NativeProvider {
    fn public_key(&mut self) -> Result<Option<Vec<u8>>> {
        let mut raw = 0;
        // SAFETY: provider is live, name is NUL-terminated UTF-16, and raw is a
        // writable output. SILENT prohibits provider UI and never changes scope.
        let status = unsafe {
            NCryptOpenKey(
                self.provider.0,
                &mut raw,
                self.name.as_ptr(),
                0,
                NCRYPT_SILENT_FLAG,
            )
        };
        // This is the documented missing-key result. Access denial, TPM failure
        // and silent-context errors must never trigger generation.
        if status == NTE_BAD_KEYSET {
            return Ok(None);
        }
        check(status, "open TPM signing key")?;
        self.accept_key(Handle(raw)).map(Some)
    }

    fn generate_key(&mut self) -> Result<Vec<u8>> {
        ensure!(self.key.is_none(), "An existing TPM key cannot be replaced");
        let mut raw = 0;
        // SAFETY: live provider, writable handle output and valid UTF-16 strings.
        // No OVERWRITE or MACHINE_KEY flag: collisions fail, scope is per user.
        check(
            unsafe {
                NCryptCreatePersistedKey(
                    self.provider.0,
                    &mut raw,
                    BCRYPT_ECDSA_P256_ALGORITHM,
                    self.name.as_ptr(),
                    0,
                    0,
                )
            },
            "create TPM P-256 signing key",
        )?;
        let key = Handle(raw);
        set_u32(&key, NCRYPT_EXPORT_POLICY_PROPERTY, 0)?;
        set_u32(&key, NCRYPT_KEY_USAGE_PROPERTY, NCRYPT_ALLOW_SIGNING_FLAG)?;
        // SAFETY: this key is owned and configured but not yet finalized.
        // Failure propagates without a software fallback or destructive retry.
        check(
            unsafe { NCryptFinalizeKey(key.0, NCRYPT_SILENT_FLAG) },
            "persist TPM signing key",
        )?;
        self.accept_key(key)
    }

    fn sign(&self, input: &[u8]) -> Result<[u8; 64]> {
        let key = self.key.as_ref().context("TPM signing key is not loaded")?;
        let digest = Sha256::digest(input);
        let mut signature = [0; 64];
        let mut written = 0;
        // SAFETY: key stays live, digest and output buffers match their lengths,
        // and ECDSA uses no padding structure. CNG emits fixed-width R || S.
        check(
            unsafe {
                NCryptSignHash(
                    key.0,
                    null(),
                    digest.as_ptr(),
                    32,
                    signature.as_mut_ptr(),
                    64,
                    &mut written,
                    NCRYPT_SILENT_FLAG,
                )
            },
            "sign DPoP proof with TPM",
        )?;
        ensure!(
            written == 64,
            "Windows TPM returned an invalid P-256 signature length"
        );
        Ok(signature)
    }
}

fn check(status: i32, operation: &str) -> Result<()> {
    if status != 0 {
        bail!(
            "Failed to {operation} (Windows CNG status 0x{:08x})",
            status as u32
        );
    }
    Ok(())
}

fn property_u32(handle: &Handle, property: *const u16) -> Result<u32> {
    let mut bytes = [0; 4];
    let mut written = 0;
    // SAFETY: the caller passes a static CNG property name, the handle is live,
    // and the writable buffer is exactly a DWORD with a separate length output.
    check(
        unsafe { NCryptGetProperty(handle.0, property, bytes.as_mut_ptr(), 4, &mut written, 0) },
        "read TPM key policy",
    )?;
    ensure!(written == 4, "Windows CNG returned an invalid policy value");
    Ok(u32::from_le_bytes(bytes))
}

fn set_u32(handle: &Handle, property: *const u16, value: u32) -> Result<()> {
    let bytes = value.to_le_bytes();
    // SAFETY: static property name, live unfinalized key and readable DWORD.
    check(
        unsafe { NCryptSetProperty(handle.0, property, bytes.as_ptr(), 4, 0) },
        "configure TPM key policy",
    )
}

fn export_public_key(key: &Handle) -> Result<Vec<u8>> {
    // BCRYPT_ECCKEY_BLOB: two DWORDs followed by 32-byte X and Y coordinates.
    let mut blob = [0; 72];
    let mut written = 0;
    // SAFETY: key is live, no wrapping key/parameter list is used, and the output
    // buffer is bounded. ECCPUBLICBLOB exports public material only.
    check(
        unsafe {
            NCryptExportKey(
                key.0,
                0,
                BCRYPT_ECCPUBLIC_BLOB,
                null(),
                blob.as_mut_ptr(),
                72,
                &mut written,
                NCRYPT_SILENT_FLAG,
            )
        },
        "read TPM public key",
    )?;
    ensure!(
        written == 72,
        "Windows TPM returned an invalid public key length"
    );
    parse_public_blob(&blob)
}

pub(crate) fn load(create: bool) -> Result<crate::platform::dpop::DpopKeyMaterial> {
    let _lock = crate::platform::state_lock::acquire("auth-signing-key.lock", "signing key")?;
    let provider = NativeProvider::open(KEY_NAME).context(
        "Windows TPM signing is unavailable; a usable TPM with P-256 support is required",
    )?;
    let key = TpmKey::load(provider, create).context("Failed loading Windows TPM DPoP key; check TPM availability and sign in again after changing signing_key_backend")?;
    Ok(crate::platform::dpop::DpopKeyMaterial {
        signer: crate::platform::dpop::DpopSigner::Tpm(key),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};
    use windows_sys::Win32::Security::Cryptography::BCRYPT_ECCPRIVATE_BLOB;
    use windows_sys::Win32::Security::Cryptography::NCryptDeleteKey;

    #[test]
    #[ignore = "requires a real Windows TPM with P-256 support; creates an isolated test key"]
    fn native_tpm_persists_signs_and_deletes_isolated_test_key() -> Result<()> {
        let name = format!(
            "scalable-cli-tpm-test-{}-{}",
            std::process::id(),
            crate::platform::dpop::random_jti()
        );
        let key = TpmKey::load(NativeProvider::open(&name)?, true)?;
        struct Cleanup<'a>(&'a NativeProvider);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                // Open a separate owned handle: successful DeleteKey consumes it.
                let mut provider = match NativeProvider::open(&String::from_utf16_lossy(
                    &self.0.name[..self.0.name.len() - 1],
                )) {
                    Ok(p) => p,
                    Err(_) => return,
                };
                if provider.public_key().is_ok()
                    && let Some(handle) = provider.key.take()
                {
                    // SAFETY: this isolated test handle is owned and valid;
                    // successful deletion frees it, so suppress Drop then.
                    if unsafe { NCryptDeleteKey(handle.0, NCRYPT_SILENT_FLAG) } == 0 {
                        std::mem::forget(handle);
                    }
                }
            }
        }
        let cleanup = Cleanup(&key.provider);
        let mut provider = NativeProvider::open(&name)?;
        let point = provider
            .public_key()?
            .context("missing TPM test public key")?;
        let reloaded = TpmKey::load(provider, false)?;
        assert_eq!(key.public_jwk(), reloaded.public_jwk());
        let verifying_key = VerifyingKey::from_sec1_bytes(&point)?;
        let input = b"native TPM DPoP signing check";
        let signature = Signature::from_slice(&reloaded.sign_dpop_input(input)?)?;
        verifying_key.verify(input, &signature)?;
        let mut private_size = 0;
        // SAFETY: live test key, valid static blob name and writable length.
        // Only query the size: even unexpected success exposes no private bytes.
        let export_status = unsafe {
            NCryptExportKey(
                reloaded.provider.key.as_ref().unwrap().0,
                0,
                BCRYPT_ECCPRIVATE_BLOB,
                null(),
                std::ptr::null_mut(),
                0,
                &mut private_size,
                NCRYPT_SILENT_FLAG,
            )
        };
        ensure!(export_status != 0, "TPM private key export must be refused");
        // CreatePersistedKey must reject the same persisted name without overwrite.
        assert!(NativeProvider::open(&name)?.generate_key().is_err());
        drop(cleanup);
        assert!(TpmKey::load(NativeProvider::open(&name)?, false).is_err());
        Ok(())
    }
}
