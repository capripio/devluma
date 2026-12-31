//! CurrentUser certificate stores (ADR 0010). Adding to or removing from `Root` makes Windows
//! show its own confirmation dialog; other stores (used by tests) don't.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::Win32::Foundation::{CRYPT_E_NOT_FOUND, GetLastError, SetLastError, WIN32_ERROR};
use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_FIND_SHA1_HASH, CERT_OPEN_STORE_FLAGS, CERT_STORE_ADD_REPLACE_EXISTING,
    CERT_STORE_PROV_SYSTEM_W, CRYPT_INTEGER_BLOB, CTL_USAGE, CertAddEncodedCertificateToStore,
    CertCloseStore, CertDeleteCertificateFromStore, CertEnumCertificatesInStore,
    CertFindCertificateInStore, CertFreeCertificateContext, CertGetEnhancedKeyUsage, CertOpenStore,
    HCERTSTORE, HCRYPTPROV_LEGACY, PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
};

/// `CERT_SYSTEM_STORE_CURRENT_USER` (wincrypt.h).
const CURRENT_USER: u32 = 0x0001_0000;

/// The CurrentUser trusted root store.
pub const ROOT: &str = "Root";

/// `szOID_PKIX_KP_SERVER_AUTH`.
const SERVER_AUTH: &[u8] = b"1.3.6.1.5.5.7.3.1";

struct Store(HCERTSTORE);

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: handle from a successful CertOpenStore, closed once.
        unsafe {
            let _ = CertCloseStore(Some(self.0), 0);
        }
    }
}

fn err(e: windows::core::Error) -> std::io::Error {
    std::io::Error::other(e.message())
}

fn open(name: &str, extra: u32) -> std::io::Result<Option<Store>> {
    let wide: Vec<u16> = OsStr::new(name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: the name outlives the call.
    let h = unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            Some(HCRYPTPROV_LEGACY::default()),
            CERT_OPEN_STORE_FLAGS(CURRENT_USER | extra),
            Some(wide.as_ptr() as *const _),
        )
    }
    .map_err(err)?;
    // With CERT_STORE_DELETE_FLAG the store is deleted and no handle is returned.
    Ok((!h.is_invalid()).then_some(Store(h)))
}

fn store(name: &str) -> std::io::Result<Store> {
    open(name, 0)?.ok_or_else(|| std::io::Error::other("store did not open"))
}

/// SHA-1 thumbprint (Windows' identifier for certificates in stores).
pub fn thumbprint(der: &[u8]) -> Vec<u8> {
    use sha1::Digest;
    sha1::Sha1::digest(der).to_vec()
}

/// Adds (or replaces) a DER certificate. On `Root`, Windows asks the user to confirm.
pub fn add(store_name: &str, der: &[u8]) -> std::io::Result<()> {
    let s = store(store_name)?;
    // SAFETY: `der` outlives the call; no output context requested.
    unsafe {
        CertAddEncodedCertificateToStore(
            Some(s.0),
            X509_ASN_ENCODING,
            der,
            CERT_STORE_ADD_REPLACE_EXISTING,
            None,
        )
    }
    .map_err(err)
}

/// True if a certificate with this SHA-1 thumbprint is in the store.
pub fn contains(store_name: &str, sha1: &[u8]) -> std::io::Result<bool> {
    let s = store(store_name)?;
    let blob = CRYPT_INTEGER_BLOB {
        cbData: sha1.len() as u32,
        pbData: sha1.as_ptr() as *mut u8,
    };
    // SAFETY: blob points to `sha1`, valid for the call; the context is freed.
    unsafe {
        let ctx = CertFindCertificateInStore(
            s.0,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            0,
            CERT_FIND_SHA1_HASH,
            Some(&blob as *const _ as *const _),
            None,
        );
        if ctx.is_null() {
            return Ok(false);
        }
        let _ = CertFreeCertificateContext(Some(ctx));
        Ok(true)
    }
}

/// Whether Windows lets this certificate vouch for web servers: no usage limits at all, or
/// limits that include server authentication (some roots are kept for code signing only).
///
/// # Safety
/// `ctx` must be a live certificate context.
unsafe fn vouches_for_servers(ctx: *const CERT_CONTEXT) -> bool {
    let mut size = 0u32;
    // SAFETY: a size query, then a call with a buffer of that size (u64s keep it aligned).
    unsafe {
        if CertGetEnhancedKeyUsage(ctx, 0, None, &mut size).is_err() || size == 0 {
            return false;
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let usage = buf.as_mut_ptr().cast::<CTL_USAGE>();
        SetLastError(WIN32_ERROR(0));
        if CertGetEnhancedKeyUsage(ctx, 0, Some(usage), &mut size).is_err() {
            return false;
        }
        let count = (*usage).cUsageIdentifier as usize;
        if count == 0 {
            // "Not found" means no limits; success with none means it's valid for nothing.
            return GetLastError().0 == CRYPT_E_NOT_FOUND.0 as u32;
        }
        std::slice::from_raw_parts((*usage).rgpszUsageIdentifier, count)
            .iter()
            .any(|oid| oid.as_bytes() == SERVER_AUTH)
    }
}

/// DER certificates in the store that Windows accepts for web servers, without the ones it
/// has explicitly distrusted (the `Disallowed` store).
pub fn server_roots(store_name: &str) -> std::io::Result<Vec<Vec<u8>>> {
    let s = store(store_name)?;
    let mut out = Vec::new();
    let mut ctx: *const CERT_CONTEXT = std::ptr::null();
    loop {
        // SAFETY: the enumeration frees the previous context, also when it ends.
        unsafe {
            ctx = CertEnumCertificatesInStore(s.0, (!ctx.is_null()).then_some(ctx));
            if ctx.is_null() {
                return Ok(out);
            }
            if vouches_for_servers(ctx) {
                let c = &*ctx;
                let der = std::slice::from_raw_parts(c.pbCertEncoded, c.cbCertEncoded as usize);
                if !contains("Disallowed", &thumbprint(der)).unwrap_or(false) {
                    out.push(der.to_vec());
                }
            }
        }
    }
}

/// Removes the certificate with this thumbprint. Returns false if it wasn't there.
/// On `Root`, Windows asks the user to confirm.
pub fn remove(store_name: &str, sha1: &[u8]) -> std::io::Result<bool> {
    let s = store(store_name)?;
    let blob = CRYPT_INTEGER_BLOB {
        cbData: sha1.len() as u32,
        pbData: sha1.as_ptr() as *mut u8,
    };
    // SAFETY: as above; CertDeleteCertificateFromStore frees the context.
    unsafe {
        let ctx = CertFindCertificateInStore(
            s.0,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            0,
            CERT_FIND_SHA1_HASH,
            Some(&blob as *const _ as *const _),
            None,
        );
        if ctx.is_null() {
            return Ok(false);
        }
        CertDeleteCertificateFromStore(ctx).map_err(err)?;
        Ok(true)
    }
}

/// Deletes a whole (non-system) store. Tests only.
#[cfg(test)]
pub fn delete_store(store_name: &str) {
    let _ = open(
        store_name,
        windows::Win32::Security::Cryptography::CERT_STORE_DELETE_FLAG.0,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_find_remove_in_a_private_store() {
        let store = format!("DevlumaTest-{}", ulid::Ulid::generate());
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["store-test.test".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let der = cert.der().to_vec();
        let thumb = thumbprint(&der);

        assert!(!contains(&store, &thumb).unwrap());
        add(&store, &der).unwrap();
        assert!(contains(&store, &thumb).unwrap());
        assert!(remove(&store, &thumb).unwrap());
        assert!(!contains(&store, &thumb).unwrap());
        assert!(
            !remove(&store, &thumb).unwrap(),
            "removing twice is a no-op"
        );
        delete_store(&store);
    }
}
