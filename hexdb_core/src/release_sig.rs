// HexDB Core Release signatures: is this file really from a HexDB release?
//
// Each release's `SHA256SUMS` and `release.json` are signed with HexDB's release key
// (minisign, Ed25519; the release workflow holds the private half). The public half is
// built in here. A hex verifies both before an update replaces anything: the signature,
// and that its trusted comment names the version and file it's meant to be ("HexDB 2.8.0
// SHA256SUMS"), so an older release's signed file can't be passed off as a newer one's.
// Only the prehashed format is accepted, not minisign's legacy one.

use anyhow::{anyhow, bail, Result};
use minisign_verify::{PublicKey, Signature};

/// HexDB's release public key (minisign key ID 0B5D1046AF056849).
pub const RELEASE_PUBLIC_KEY: &str = "RWRJaAWvRhBdC4KxSmsWuyilQEN/KA0MHYHI502i1Nbozm9uq+wkHbt+";

/// Check that `data` is the release file `file` of `version`, signed with `public_key`
/// (`RELEASE_PUBLIC_KEY` outside tests).
pub fn verify_with(public_key: &str, data: &[u8], signature: &str, version: &str, file: &str) -> Result<()> {
    let key = PublicKey::from_base64(public_key).map_err(|e| anyhow!("the release key can't be read: {}", e))?;
    let sig = Signature::decode(signature).map_err(|e| anyhow!("{}'s signature can't be read: {}", file, e))?;
    key.verify(data, &sig, false).map_err(|e| anyhow!("{} isn't signed by HexDB's release key: {}", file, e))?;
    let expected = format!("HexDB {} {}", version.trim_start_matches('v'), file);
    if sig.trusted_comment().trim() != expected {
        bail!("{}'s signature is for '{}', not '{}'", file, sig.trusted_comment().trim(), expected);
    }
    Ok(())
}

/// Check that `data` is the release file `file` of `version`, signed by HexDB.
pub fn verify(data: &[u8], signature: &str, version: &str, file: &str) -> Result<()> {
    verify_with(RELEASE_PUBLIC_KEY, data, signature, version, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Signed with the release key on 2026-12-03 (`minisign -S -t "HexDB 9.9.9 SHA256SUMS"`).
    const DATA: &[u8] = b"abc123  hexdb-v9.9.9-x86_64-unknown-linux-gnu.tar.gz\n";
    const SIG: &str = "untrusted comment: signature from minisign secret key
RURJaAWvRhBdC0zfxoaAUpLdjPfUdlPuna00PAZ9EIwufiFLurZw2wkqXd3s9Qmz1kV7o+gITlo9s3xBD6JIIqAmIvfNEQ6DCwo=
trusted comment: HexDB 9.9.9 SHA256SUMS
UT1CIxXHROCSAFskUyrdIv/K9y/yMcxH3+cPMEHJDcLnhmtqSsl+Jbg3D63mjlismvOVHDFNIb3Kq2mXYq6nAw==
";

    #[test]
    fn a_release_signature_verifies_and_nothing_else_does() {
        verify(DATA, SIG, "9.9.9", "SHA256SUMS").expect("the signed file verifies");
        verify(DATA, SIG, "v9.9.9", "SHA256SUMS").expect("a leading v is fine");
        // Changed bytes, another version, another file: all refused.
        assert!(verify(b"abc124  hexdb-v9.9.9-x86_64-unknown-linux-gnu.tar.gz\n", SIG, "9.9.9", "SHA256SUMS").is_err());
        assert!(verify(DATA, SIG, "9.9.10", "SHA256SUMS").unwrap_err().to_string().contains("is for 'HexDB 9.9.9 SHA256SUMS'"));
        assert!(verify(DATA, SIG, "9.9.9", "release.json").is_err());
        // Another key.
        assert!(verify_with("RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3", DATA, SIG, "9.9.9", "SHA256SUMS").is_err());
    }
}
