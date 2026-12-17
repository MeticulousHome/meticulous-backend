//! Ed25519 signing, base64url encoding, SHA-256 digests, and canonical v1/v2
//! Community request signing strings.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const AUDIENCE: &str = "meticulous-community";

pub const PATH_EXCHANGE: &str = "/api/machine-uploads/v1/enrollments/exchange";
pub const PATH_TOKEN: &str = "/api/machine-uploads/v1/token";
pub const PATH_SHOTS: &str = "/api/machine-uploads/v1/shots";
pub const PATH_REVOKE_CURRENT: &str = "/api/machine-uploads/v1/installations/current";
pub const PATH_PROFILE_SYNC: &str = "/api/machine-uploads/v1/profile-sync";
pub const PATH_PROFILE_SYNC_ACTIVE_PROFILE: &str =
    "/api/machine-uploads/v1/profile-sync/active-profile";
pub const PATH_PROFILE_SYNC_CHANGES: &str = "/api/machine-uploads/v1/profile-sync/changes";
pub const PATH_PROFILE_SYNC_DELIVERY_PREFIX: &str =
    "/api/machine-uploads/v1/profile-sync/deliveries/";
pub const PATH_EQUIPMENT_CONTEXT: &str = "/api/machine-uploads/v1/equipment-context";

pub const HEADER_INSTALLATION_ID: &str = "x-meticulous-installation-id";
pub const HEADER_KEY_ID: &str = "x-meticulous-key-id";
pub const HEADER_KEY_VERSION: &str = "x-meticulous-key-version";
pub const HEADER_TIMESTAMP: &str = "x-meticulous-timestamp";
pub const HEADER_NONCE: &str = "x-meticulous-nonce";
pub const HEADER_REQUEST_ID: &str = "x-meticulous-request-id";
pub const HEADER_SIGNATURE: &str = "x-meticulous-signature";
pub const HEADER_IDEMPOTENCY_KEY: &str = "x-meticulous-idempotency-key";
pub const HEADER_CAPABILITIES: &str = "x-meticulous-capabilities";

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn base64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn base64url_decode(value: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(value.as_bytes())
        .map_err(|e| format!("invalid base64url: {e}"))
}

pub fn random_bytes_32() -> [u8; 32] {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    buf
}

pub fn random_nonce() -> String {
    let mut buf = [0u8; 16];
    rand::rng().fill_bytes(&mut buf);
    base64url_encode(&buf)
}

pub fn keypair_from_seed_b64(seed_b64: &str) -> Result<Ed25519KeyPair, String> {
    let seed = base64url_decode(seed_b64)?;
    if seed.len() != 32 {
        return Err("Ed25519 private seed must be 32 bytes".into());
    }
    Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| "invalid Ed25519 seed".into())
}

pub fn generate_keypair_strings() -> Result<(String, String), String> {
    let seed = random_bytes_32();
    let seed_b64 = base64url_encode(&seed);
    let keypair = keypair_from_seed_b64(&seed_b64)?;
    let public_b64 = base64url_encode(keypair.public_key().as_ref());
    Ok((seed_b64, public_b64))
}

pub fn sign_string(seed_b64: &str, canonical: &str) -> Result<String, String> {
    let keypair = keypair_from_seed_b64(seed_b64)?;
    let sig = keypair.sign(canonical.as_bytes());
    Ok(base64url_encode(sig.as_ref()))
}

pub fn canonicalize_enrollment_exchange(
    method: &str,
    path: &str,
    installation_id: Uuid,
    timestamp: i64,
    nonce: &str,
    request_id: Uuid,
    body_sha256: &str,
) -> String {
    format!(
        "meticulous-enrollment-exchange-v1\n\
         method:{}\n\
         path:{path}\n\
         audience:{AUDIENCE}\n\
         installation-id:{}\n\
         timestamp:{timestamp}\n\
         nonce:{nonce}\n\
         request-id:{}\n\
         body-sha256:{}\n",
        method.to_uppercase(),
        installation_id.to_string().to_lowercase(),
        request_id.to_string().to_lowercase(),
        body_sha256.to_lowercase(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn canonicalize_signed_request(
    method: &str,
    path: &str,
    key_id: Uuid,
    key_version: u32,
    timestamp: i64,
    nonce: &str,
    request_id: Uuid,
    body_sha256: &str,
) -> String {
    format!(
        "meticulous-machine-request-v1\n\
         method:{}\n\
         path:{path}\n\
         audience:{AUDIENCE}\n\
         key-id:{}\n\
         key-version:{key_version}\n\
         timestamp:{timestamp}\n\
         nonce:{nonce}\n\
         request-id:{}\n\
         body-sha256:{}\n",
        method.to_uppercase(),
        key_id.to_string().to_lowercase(),
        request_id.to_string().to_lowercase(),
        body_sha256.to_lowercase(),
    )
}

pub fn deterministic_shot_idempotency_key(installation_id: Uuid, source_shot_id: &str) -> String {
    let input = format!(
        "meticulous-machine-shot-idempotency-v1\n{}\n{source_shot_id}\n",
        installation_id.to_string().to_lowercase()
    );
    sha256_hex(input.as_bytes())
}

pub fn deterministic_profile_change_idempotency_key(
    installation_id: Uuid,
    machine_profile_id: &str,
    state: &str,
) -> String {
    let input = format!(
        "meticulous-machine-profile-change-v1\n{}\n{}\n{state}\n",
        installation_id.to_string().to_lowercase(),
        machine_profile_id.to_lowercase()
    );
    sha256_hex(input.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinned directly to `meticulous_community/src/lib/machine-upload/test-vectors/v1.json`.
    #[test]
    fn reproduces_frozen_community_v1_signing_vectors() {
        let seed = "nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A";
        let expected_pub = "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo";
        let installation_id =
            Uuid::parse_str("11111111-1111-4111-8111-111111111111").expect("valid uuid");
        let key_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").expect("valid uuid");

        let kp = keypair_from_seed_b64(seed).expect("seed");
        assert_eq!(base64url_encode(kp.public_key().as_ref()), expected_pub);

        let ex_body = r#"{"contractVersion":1,"installationId":"11111111-1111-4111-8111-111111111111","challenge":"ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8"}"#;
        let ex_hash = sha256_hex(ex_body.as_bytes());
        assert_eq!(
            ex_hash,
            "53e9436863bb0205c58ec4ea169b30ce644b0533aef6bfb3591a3d650b2f6f82"
        );
        let ex_canonical = canonicalize_enrollment_exchange(
            "POST",
            PATH_EXCHANGE,
            installation_id,
            1786700000,
            "EBESExQVFhcYGRobHB0eHw",
            Uuid::parse_str("77777777-7777-4777-8777-777777777777").expect("uuid"),
            &ex_hash,
        );
        let ex_sig = sign_string(seed, &ex_canonical).expect("sign");
        assert_eq!(
            ex_sig,
            "nPVi7xQJ1Sn9GS0iWpTAegP6VKoFDRZtiq-AEE54E_dcqxUTcGbgq0fh3oyx0kLm2eW5Gx9SclVTAHvQOQnbAg"
        );

        let shot_body = r#"{"contractVersion":1,"shot":{"id":"shot-vector-001","time":1720000000,"profile_name":"Vector","profile":{"name":"Vector","unknown_future_field":{"kept":true}},"data":[{"time":0,"shot":{"pressure":0,"flow":0,"weight":0}}]}}"#;
        let shot_hash = sha256_hex(shot_body.as_bytes());
        assert_eq!(
            shot_hash,
            "41dbe46dcd37cbbabb31c326adb363bbcf0070e6fd827a4a0a652d155e071306"
        );
        let req_canonical = canonicalize_signed_request(
            "POST",
            PATH_SHOTS,
            key_id,
            3,
            1786700000,
            "AAECAwQFBgcICQoLDA0ODw",
            Uuid::parse_str("33333333-3333-4333-8333-333333333333").expect("uuid"),
            &shot_hash,
        );
        let req_sig = sign_string(seed, &req_canonical).expect("sign");
        assert_eq!(
            req_sig,
            "fvIdgP7NOYaZDZOU57WfAlklhte9QGw0gExZPBpPJ_1pSyvTwQseEjRTfc-dd_ltPz_o6A_63q4Zm-itVvbADw"
        );
        assert_eq!(
            deterministic_shot_idempotency_key(installation_id, "shot-vector-001"),
            "0d688498617229c54549f26102e48d69ba7ec01fb6922c406f6412f802096875"
        );
    }
}
