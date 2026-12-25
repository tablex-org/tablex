//! The sign-in against the offline rig: what goes to the token server and to Spanner, when a token
//! is renewed, and what a refusal says.

use crate::testing::*;
use crate::{api::SHORT, config::Config, Connection};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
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
    let pkcs1 = rsa::PrivateKey::from_pkcs8_pem(&key().private_pem).unwrap().to_pkcs1_pem(LineEnding::LF).unwrap();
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

#[test]
#[ignore = "needs TABLEX_GAUTH_PYTHON, a python with google-auth and requests (see tests/gauth_signin.py)"]
fn google_auth_sends_what_the_driver_sends() {
    let python = std::env::var("TABLEX_GAUTH_PYTHON").expect("set TABLEX_GAUTH_PYTHON");
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gauth_signin.py");
    let claims = |jwt: &str, part: usize| -> Value {
        let bytes = URL_SAFE_NO_PAD.decode(jwt.split('.').nth(part).unwrap()).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    };
    for kind in 0..2 {
        let rig = Rig::new(fake_spanner("GOOGLE_STANDARD_SQL"));
        let mut content = both_files(&rig)[kind].clone();
        content["quota_project_id"] = json!("billing-project");
        let file = TempFile::new(&content.to_string());
        let connection = Connection::open(Config::parse(&rig.uri("db", &file)).unwrap()).expect("the driver signs in");
        let output = std::process::Command::new(&python)
            .arg(&script)
            .arg(file.path())
            .args(crate::auth::SCOPES.split(' '))
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .output()
            .expect("run python");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let theirs: Value = serde_json::from_slice(&output.stdout).expect("headers");
        drop(connection);

        let state = rig.state.lock().unwrap();
        let [ours_token, theirs_token] = state.token_requests.as_slice() else { panic!("two sign-ins") };
        assert_eq!((&ours_token.method, &ours_token.path), (&theirs_token.method, &theirs_token.path));
        assert_eq!(ours_token.headers["content-type"], theirs_token.headers["content-type"]);
        let (ours_form, theirs_form) = (ours_token.form(), theirs_token.form());
        let fields = |form: &std::collections::HashMap<String, String>| {
            let mut names: Vec<String> = form.keys().cloned().collect();
            names.sort();
            names
        };
        assert_eq!(fields(&ours_form), fields(&theirs_form), "kind {kind}");
        for (name, value) in &ours_form {
            if name != "assertion" {
                assert_eq!(value, &theirs_form[name], "{name}");
            }
        }
        if kind == 0 {
            let (ours, theirs) = (&ours_form["assertion"], &theirs_form["assertion"]);
            assert_eq!(claims(ours, 0), claims(theirs, 0), "JWT header");
            let (mut ours, mut theirs) = (claims(ours, 1), claims(theirs, 1));
            for claims in [&mut ours, &mut theirs] {
                let issued = claims["iat"].as_i64().unwrap();
                assert_eq!(claims["exp"].as_i64().unwrap() - issued, 3600);
                claims.as_object_mut().unwrap().retain(|name, _| name != "iat" && name != "exp");
            }
            assert_eq!(ours, theirs, "JWT claims");
        }
        // The headers of an API call that come from the credentials.
        let call = &state.spanner_requests[0];
        assert_eq!(call.headers["authorization"], "Bearer ya29.test-token-1");
        assert_eq!(theirs["authorization"], "Bearer ya29.test-token-2");
        assert_eq!(call.headers["x-goog-user-project"], "billing-project");
        // The one difference found: `google-auth` takes `quota_project_id` from an `authorized_user`
        // file only (a key file has none as Google writes it); the driver sends it from either.
        let expected = (kind == 1).then_some("billing-project");
        assert_eq!(theirs.get("x-goog-user-project").and_then(Value::as_str), expected);
        eprintln!("kind {kind}: form fields {:?} agree", fields(&ours_form));
    }
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn the_sign_in_works_in_front_of_the_emulator() {
    let endpoint = std::env::var("TABLEX_SPANNER_ENDPOINT").expect("set TABLEX_SPANNER_ENDPOINT");
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let forward = {
        let (agent, endpoint) = (agent.clone(), endpoint.clone());
        move |request: &Request| {
            let builder = ureq::http::Request::builder().method(request.method.as_str()).uri(format!("{endpoint}{}", request.path));
            let reply = match request.method.as_str() {
                "GET" => agent.run(builder.body(()).unwrap()),
                _ => agent.run(builder.body(request.body.clone()).unwrap()),
            };
            let mut reply = reply.expect("the emulator");
            let body = reply.body_mut().read_to_vec().expect("body");
            Response { status: reply.status().as_u16(), pieces: vec![body], ..Response::default() }
        }
    };
    let send = |method: &str, path: &str, body: Option<Value>| {
        let body = body.map(|body| body.to_string().into_bytes()).unwrap_or_default();
        forward(&Request { method: method.into(), path: path.into(), headers: Default::default(), body })
    };
    let database = format!("tx-sign-{}", std::process::id() % 100_000);
    let path = format!("/v1/projects/tablex-test/instances/dev/databases/{database}");
    let made = send("POST", "/v1/projects/tablex-test/instances/dev/databases", Some(json!({"createStatement": format!("CREATE DATABASE `{database}`")})));
    assert_eq!(made.status, 200, "{}", String::from_utf8_lossy(&made.pieces[0]));

    for kind in 0..2 {
        let rig = Rig::new(forward.clone());
        rig.state.lock().unwrap().lifetime = 2;
        let file = TempFile::new(&both_files(&rig)[kind].to_string());
        let kit = Kit::connect(&rig.uri(&database, &file)).unwrap_or_else(|error| panic!("kind {kind}: {error}"));
        assert_eq!(kit.query("SELECT 1").expect("query").first(), "1");
        // The token ends; the next call signs in again.
        std::thread::sleep(Duration::from_millis(2100));
        assert_eq!(kit.query("SELECT 2").expect("after expiry").first(), "2");
        assert_eq!(rig.state.lock().unwrap().token_requests.len(), 2);
        // The server forgets the token: a 401, one renewal, the same call again.
        rig.state.lock().unwrap().live.clear();
        assert_eq!(kit.query("SELECT 3").expect("after a 401").first(), "3");
        assert_eq!(rig.state.lock().unwrap().token_requests.len(), 3);
        {
            let mut state = rig.state.lock().unwrap();
            state.live.clear();
            state.revoked = true;
        }
        let error = kit.query("SELECT 4").expect_err("revoked");
        let message = error["message"].as_str().unwrap();
        let expected = if kind == 0 { "account not found" } else { "gcloud auth application-default login" };
        assert!(message.contains(expected) && !message.contains("ya29."), "{message}");
    }
    assert_eq!(send("DELETE", &path, None).status, 200);
}
