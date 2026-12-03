//! Answering passkey ceremonies as the phone or Mac would, with a software
//! passkey. It can't keep discoverable passkeys or find one by itself, so the
//! helpers play the browser's part: they relax the registration request,
//! name the passkey to use, and pass on the User ID, none of which the
//! signature covers.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use posthouse_server::state::Settings;
use serde_json::{Value, json};
use sqlx::PgPool;
use url::Url;
use uuid::Uuid;
use webauthn_authenticator_rs::WebauthnAuthenticator;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::{CreationChallengeResponse, RequestChallengeResponse};

pub fn origin() -> Url {
    Settings::default().origin
}

pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Answers registration options, given as the browser receives them, the
/// way the website's script hands the result back: the browser's JSON form,
/// reporting the passkey as discoverable.
pub fn answer_registration(authenticator: &mut SoftPasskey, public_key: &Value) -> Value {
    let mut options: CreationChallengeResponse =
        serde_json::from_value(json!({ "publicKey": public_key })).unwrap();
    let selection = options.public_key.authenticator_selection.as_mut().unwrap();
    assert!(
        selection.require_resident_key,
        "the server asks for a discoverable passkey"
    );
    selection.require_resident_key = false;
    selection.resident_key = None;
    let credential = authenticator.do_registration(origin(), options).unwrap();
    let mut credential = serde_json::to_value(&credential).unwrap();
    credential.as_object_mut().unwrap().remove("extensions");
    credential["clientExtensionResults"] = json!({ "credProps": { "rk": true } });
    credential
}

/// Answers sign-in options, as the sync spec gives them, with the User's
/// passkey: the `credential` of a finishing request.
pub async fn answer_sign_in(
    authenticator: &mut SoftPasskey,
    db: &PgPool,
    options: &Value,
    user: Uuid,
) -> Value {
    let credential_id: Vec<u8> =
        sqlx::query_scalar("SELECT credential_id FROM passkeys WHERE user_id = $1")
            .bind(user)
            .fetch_one(db)
            .await
            .unwrap();
    let request: RequestChallengeResponse = serde_json::from_value(json!({
        "publicKey": {
            "challenge": options["challenge"],
            "timeout": options["timeout_ms"],
            "rpId": options["rp_id"],
            "allowCredentials": [{ "type": "public-key", "id": b64(&credential_id) }],
            "userVerification": options["user_verification"],
        },
        "mediation": null,
    }))
    .unwrap();
    let assertion = authenticator.do_authentication(origin(), request).unwrap();
    json!({
        "id": assertion.id,
        "client_data_json": b64(&assertion.response.client_data_json),
        "authenticator_data": b64(&assertion.response.authenticator_data),
        "signature": b64(&assertion.response.signature),
        "user_handle": b64(user.as_bytes()),
    })
}
