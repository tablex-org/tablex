//! The sign-in against the offline rig: what goes to the token server and to Spanner, when a token
//! is renewed, and what a refusal says.

use crate::testing::*;
use crate::{api::SHORT, config::Config, Connection};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn open(rig: &Rig, file: &Value) -> Result<Connection, String> {
    let file = TempFile::new(&file.to_string());
    let config = Config::parse(&rig.uri("db", &file)).map_err(|error| error.message)?;
    Connection::open(config).map_err(|error| error.message)
}

fn database(connection: &Connection) -> Result<Value, String> {
    connection.api.call("GET", &connection.api.database, None, SHORT, &|| false).map_err(|error| error.message())
}

fn both_files(rig: &Rig) -> [Value; 2] {
    [rig.service_account(&key().private_pem), rig.authorized_user()]
}

#[test]
fn both_file_types_sign_in_and_one_token_serves_every_call() {
    for kind in 0..2 {
        let rig = Rig::new(fake_spanner("POSTGRESQL"));
        let connection = open(&rig, &both_files(&rig)[kind]).expect("sign in");
        assert_eq!(connection.dialect, crate::dialect::Dialect::Postgres);
        database(&connection).expect("a second call");
        let state = rig.state.lock().unwrap();
        assert_eq!(state.token_requests.len(), 1, "kind {kind}");
        assert_eq!(state.spanner_requests.len(), 3);
        for request in &state.spanner_requests {
            assert_eq!(request.headers.get("authorization").map(String::as_str), Some("Bearer ya29.test-token-1"));
            assert!(!request.headers.contains_key("x-goog-user-project"));
        }
        let form = state.token_requests[0].form();
        if kind == 1 {
            // What was granted at sign-in is what the token has: no scope is asked.
            assert!(!form.contains_key("scope"), "{form:?}");
        }
    }
}

#[test]
fn a_pkcs1_key_signs_too() {
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    use rsa::pkcs8::DecodePrivateKey;
    let pkcs1 = rsa::RsaPrivateKey::from_pkcs8_pem(&key().private_pem).unwrap().to_pkcs1_pem(LineEnding::LF).unwrap();
    let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    open(&rig, &rig.service_account(&pkcs1)).expect("sign in");
}

#[test]
fn the_quota_project_goes_in_its_header() {
    let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    let mut file = rig.authorized_user();
    file["quota_project_id"] = json!("billing-project");
    open(&rig, &file).expect("sign in");
    let state = rig.state.lock().unwrap();
    assert!(state.spanner_requests.iter().all(|request| request.headers.get("x-goog-user-project").map(String::as_str) == Some("billing-project")));
}

#[test]
fn a_token_is_renewed_before_it_ends() {
    let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    rig.state.lock().unwrap().lifetime = 2;
    let connection = open(&rig, &rig.authorized_user()).expect("sign in");
    // Renewed a fifth of its life before the end.
    std::thread::sleep(Duration::from_millis(1700));
    database(&connection).expect("after expiry");
    let state = rig.state.lock().unwrap();
    assert_eq!(state.token_requests.len(), 2);
    let last = state.spanner_requests.last().unwrap();
    assert_eq!(last.headers.get("authorization").map(String::as_str), Some("Bearer ya29.test-token-2"));
    assert_eq!(state.spanner_requests.len(), 3, "no request was refused and sent again");
}

#[test]
fn a_401_renews_once_and_sends_again() {
    let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    let connection = open(&rig, &rig.service_account(&key().private_pem)).expect("sign in");
    rig.state.lock().unwrap().live.clear();
    database(&connection).expect("renewed");
    assert_eq!(rig.state.lock().unwrap().token_requests.len(), 2);

    // A server that refuses every token: one renewal, then its refusal.
    let refusing = Rig::new(|_| Response::json(401, json!({"error": {"code": 401, "status": "UNAUTHENTICATED", "message": "no"}})));
    let error = open(&refusing, &refusing.authorized_user()).err().expect("refused");
    assert!(error.contains("no (UNAUTHENTICATED)"), "{error}");
    let state = refusing.state.lock().unwrap();
    assert_eq!((state.token_requests.len(), state.spanner_requests.len()), (2, 2));
}

#[test]
fn callers_that_find_no_token_wait_for_one_renewal() {
    let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    let connection = open(&rig, &rig.authorized_user()).expect("sign in");
    {
        let mut state = rig.state.lock().unwrap();
        state.live.clear();
        state.delay = Duration::from_millis(200);
    }
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| database(&connection).expect("renewed"));
        }
    });
    assert_eq!(rig.state.lock().unwrap().token_requests.len(), 2);
}

#[test]
fn a_cancel_ends_the_wait_for_a_token_at_once() {
    let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    let connection = open(&rig, &rig.authorized_user()).expect("sign in");
    {
        let mut state = rig.state.lock().unwrap();
        state.live.clear();
        state.delay = Duration::from_secs(20);
    }
    let started = Instant::now();
    let error = connection
        .api
        .call("GET", &connection.api.database, None, SHORT, &|| started.elapsed() > Duration::from_millis(200))
        .expect_err("cancelled");
    assert!(error.cancelled() && !error.outcome_unknown(), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn refusals_say_what_to_do_and_hold_nothing_secret() {
    let secrets = |file: &Value| {
        [
            CLIENT_SECRET.to_owned(),
            REFRESH_TOKEN.to_owned(),
            "ya29.".to_owned(),
            "eyJ".to_owned(),
            "PRIVATE KEY".to_owned(),
            file["private_key"].as_str().map(|pem| pem.lines().nth(1).unwrap()[..24].to_owned()).unwrap_or_else(|| "none".into()),
        ]
    };
    let check = |file: &Value, rig: &Rig, expected: &str| {
        let error = open(rig, file).err().expect(expected);
        assert!(error.contains(expected), "expected `{expected}` in `{error}`");
        for secret in secrets(file).iter().filter(|secret| *secret != "none") {
            assert!(!error.contains(secret.as_str()), "{error}");
        }
    };
    let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    let [account, user] = both_files(&rig);

    // Revoked.
    rig.state.lock().unwrap().revoked = true;
    check(&user, &rig, "run `gcloud auth application-default login` again");
    check(&account, &rig, "account not found");
    rig.state.lock().unwrap().revoked = false;

    // A key the server does not know, and a clock an hour off.
    check(&rig.service_account(&other_key().private_pem), &rig, "refused the key");
    rig.state.lock().unwrap().skew = -3600;
    check(&account, &rig, "clock is 60 minutes ahead");
    rig.state.lock().unwrap().skew = 3600;
    check(&account, &rig, "clock is 60 minutes behind");
    rig.state.lock().unwrap().skew = 0;

    let mut unknown_client = user.clone();
    unknown_client["client_id"] = json!("other");
    check(&unknown_client, &rig, "does not know the OAuth client");

    // A server that quotes the secret back.
    rig.state.lock().unwrap().answer = Some((400, json!({"error": "invalid_request", "error_description": format!("bad {REFRESH_TOKEN}")})));
    check(&user, &rig, "invalid_request: bad ***");
    rig.state.lock().unwrap().answer = Some((500, json!({})));
    check(&user, &rig, "answered HTTP 500");
    rig.state.lock().unwrap().answer = Some((200, json!({"token_type": "Bearer"})));
    check(&user, &rig, "without an access token");
    assert!(rig.state.lock().unwrap().spanner_requests.is_empty(), "nothing went to Spanner without a token");
}

#[test]
fn unusable_files_are_refused_with_the_reason() {
    let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    let refused = |content: &str, expected: &str| {
        let file = TempFile::new(content);
        let config = Config::parse(&rig.uri("db", &file)).unwrap();
        let error = Connection::open(config).err().expect(expected).message;
        assert!(error.contains(expected), "expected `{expected}` in `{error}`");
        assert!(!error.contains("sekrit"), "{error}");
    };
    refused("not json sekrit", "is not a JSON credential file");
    refused(r#"{"type": 5, "x": "sekrit"}"#, "is not a JSON credential file");
    refused(r#"{"refresh_token": "sekrit"}"#, "it has no `type`");
    for kind in ["external_account", "impersonated_service_account", "gdch_service_account"] {
        refused(&json!({"type": kind, "x": "sekrit"}).to_string(), "gcloud auth application-default login");
    }
    refused(r#"{"type": "sekrit"}"#, "not one tablex knows");
    refused(r#"{"type": "authorized_user", "client_id": "a", "client_secret": "sekrit"}"#, "has no `refresh_token`");
    refused(&json!({"type": "service_account", "client_email": EMAIL, "private_key": "sekrit"}).to_string(), "private key");
    let mut remote = rig.authorized_user();
    remote["token_uri"] = json!("http://example.com/token");
    refused(&remote.to_string(), "must be an https address");

    let missing = Config::parse(&format!("spanner://p/i/db?endpoint={}&credentials=/no/such/file.json", rig.server.url)).unwrap();
    let error = Connection::open(missing).err().expect("missing").message;
    assert!(error.contains("no credential file at /no/such/file.json"), "{error}");
    assert!(rig.state.lock().unwrap().token_requests.is_empty());
}

#[test]
fn a_token_is_sent_to_the_named_server_and_no_redirect_is_followed() {
    let elsewhere = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
    let target = elsewhere.server.url.clone();
    let rig = Rig::new(move |request| {
        let mut response = Response::json(302, json!({}));
        response.headers.push(("location".into(), format!("{target}{}", request.path)));
        response
    });
    assert!(open(&rig, &rig.authorized_user()).is_err());
    assert!(elsewhere.state.lock().unwrap().spanner_requests.is_empty());
}

#[test]
fn without_credentials_the_emulator_gets_no_authorization() {
    let server = serve({
        let fake = fake_spanner("GOOGLE_STANDARD_SQL");
        move |request| {
            assert!(!request.headers.contains_key("authorization"), "{request:?}");
            fake(request)
        }
    });
    let config = Config::parse(&format!("spanner://tablex-test/dev/db?endpoint={}", server.url)).unwrap();
    Connection::open(config).expect("no sign-in");
}
