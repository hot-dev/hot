//! Sign-in to MCP services with a Hot account: what a client, a browser and a
//! user see.
use crate::privileged_fixture::{self, PrivilegedDb, TestResult};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use hot::db::mcp_tool::McpTool;
use hot::db::oauth::OAuthGrant;
use hot::db::{
    BootstrapOperation, Build, DatabasePool, DatabaseScope, Env, MaintenanceOperation, Org,
    TestData, insert_test_data, org::OrgUser, user::User,
};
use hot_app::test_support::{TestClient, TestResponse};
use serde_json::{Value as JsonValue, json};
use url::Url;
use uuid::Uuid;

/// The example of RFC 7636, appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const CALLBACK: &str = "https://client.example.com/callback?from=hot";
/// Where another program on the user's machine could listen.
const LOCAL_CALLBACK: &str = "http://127.0.0.1/callback";
const ISSUER: &str = "http://localhost:4680";

struct Setup {
    client: TestClient,
    /// For what tests prepare. The app's own database may be restricted.
    admin: DatabasePool,
    data: TestData,
    /// The URL of the `billing` service, up to its name.
    services: String,
    client_id: String,
}

async fn send_json(client: &TestClient, path: &str, body: String) -> TestResponse {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, "https://client.example.com")
        .header("sec-fetch-site", "cross-site")
        .body(Body::from(body))
        .unwrap();
    client.app.send(request).await
}

fn parse(response: &TestResponse) -> JsonValue {
    serde_json::from_str(&response.body).unwrap_or_else(|_| panic!("not JSON: {}", response.body))
}

fn conf() -> hot::val::Val {
    hot::val!({
        "app": {"host": "localhost", "port": 4680},
        "api": {"host": "localhost", "port": 4681}
    })
}

async fn setup() -> Setup {
    let client = TestClient::new_with_conf(conf()).await;
    let admin = client.db().as_ref().clone();
    prepare(client, admin).await
}

async fn prepare(mut client: TestClient, admin: DatabasePool) -> Setup {
    let data = insert_test_data(&admin).await.unwrap();
    let admin = admin.with_scope(DatabaseScope::Environment {
        org_id: data.org_id,
        env_id: data.env_id,
    });
    let db = &admin;
    for (service, auth) in [("billing", "hot"), ("internal", "required")] {
        let tool = serde_json::from_value(json!({
            "ns": "::billing", "var": service, "name": service, "auth_mode": auth,
            "meta": {"mcp": {"service": service, "auth": auth}},
        }))
        .unwrap();
        McpTool::insert_mcp_tool_from_val(db, &data.build_id, service, &tool)
            .await
            .unwrap();
    }
    Build::deploy_build(db, &data.build_id, &data.user_id)
        .await
        .unwrap();
    let org = Org::get_org_uncached(db, &data.org_id).await.unwrap();
    let env = Env::get_env(db, &data.env_id).await.unwrap();
    let services = format!("http://localhost:4681/mcp/{}/{}", org.slug, env.name);
    let registered = send_json(
        &client,
        "/oauth/register",
        json!({
            "client_name": "Notes <b>App</b>",
            "redirect_uris": [CALLBACK, LOCAL_CALLBACK, "notes://callback"],
            "grant_types": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_method": "client_secret_post",
        })
        .to_string(),
    )
    .await;
    registered.assert_status(StatusCode::CREATED);
    let registered = parse(&registered);
    assert_eq!(
        registered["redirect_uris"],
        json!([CALLBACK, LOCAL_CALLBACK])
    );
    assert_eq!(registered["token_endpoint_auth_method"], "none");
    assert!(registered.get("client_secret").is_none());
    client.login_as(&data.user_id);
    Setup {
        client,
        admin,
        data,
        services,
        client_id: registered["client_id"].as_str().unwrap().to_string(),
    }
}

impl Setup {
    fn auth_db(&self) -> DatabasePool {
        self.client
            .db()
            .with_scope(DatabaseScope::Bootstrap(BootstrapOperation::Authentication))
    }

    /// A good authorization request, with some parameters replaced. An empty
    /// value leaves the parameter out.
    fn request(&self, replace: &[(&str, &str)]) -> Vec<(String, String)> {
        let resource = format!("{}/billing", self.services);
        let mut request = vec![
            ("response_type", "code"),
            ("client_id", &self.client_id),
            ("redirect_uri", CALLBACK),
            ("code_challenge", CHALLENGE),
            ("code_challenge_method", "S256"),
            ("resource", &resource),
            ("state", "s&t=1"),
            ("scope", "mcp offline_access"),
        ];
        for (name, value) in replace {
            request.retain(|(existing, _)| existing != name);
            if !value.is_empty() {
                request.push((name, value));
            }
        }
        request
            .into_iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    async fn open(&mut self, replace: &[(&str, &str)]) -> TestResponse {
        let mut url = Url::parse("http://localhost/oauth/authorize").unwrap();
        url.query_pairs_mut().extend_pairs(self.request(replace));
        let path = format!("{}?{}", url.path(), url.query().unwrap());
        self.client.get(&path).await
    }

    async fn answer(&mut self, decision: &str, replace: &[(&str, &str)]) -> TestResponse {
        let mut request = self.request(replace);
        request.push(("decision".to_string(), decision.to_string()));
        let form: Vec<(&str, &str)> = request
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        self.client.post_form("/oauth/authorize", &form).await
    }

    async fn code(&mut self) -> String {
        param(&self.answer("allow", &[]).await, "code").expect("a code")
    }

    async fn token(&mut self, form: &[(&str, &str)]) -> (StatusCode, JsonValue) {
        let client_id = self.client_id.clone();
        let mut form = form.to_vec();
        if !form.iter().any(|(name, _)| *name == "client_id") {
            form.push(("client_id", &client_id));
        }
        let response = self.client.post_form("/oauth/token", &form).await;
        assert_eq!(response.headers[header::CACHE_CONTROL], "no-store");
        (response.status, parse(&response))
    }

    async fn exchange(&mut self, code: &str) -> (StatusCode, JsonValue) {
        self.token(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", VERIFIER),
            ("redirect_uri", CALLBACK),
        ])
        .await
    }

    async fn refresh(&mut self, token: &str) -> (StatusCode, JsonValue) {
        self.token(&[("grant_type", "refresh_token"), ("refresh_token", token)])
            .await
    }

    async fn is_live(&self, access_token: &JsonValue) -> bool {
        OAuthGrant::verify_access_token(&self.auth_db(), access_token.as_str().unwrap())
            .await
            .is_ok()
    }

    async fn add_user(&self, email: &str, member: bool) -> Uuid {
        let user_id = Uuid::now_v7();
        let db = &self.admin;
        User::insert_user(db, &user_id, email, None, Some(&self.data.user_id))
            .await
            .unwrap();
        if member {
            OrgUser::insert_org_user(
                db,
                &Uuid::now_v7(),
                &self.data.org_id,
                &user_id,
                None,
                &self.data.user_id,
            )
            .await
            .unwrap();
        }
        user_id
    }
}

/// A query parameter of the address a response sends the browser to.
fn param(response: &TestResponse, name: &str) -> Option<String> {
    let url = Url::parse(response.location()?).unwrap();
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

#[tokio::test]
async fn the_metadata_describes_what_the_server_does() {
    let mut setup = setup().await;
    let response = setup
        .client
        .get_with_headers(
            "/.well-known/oauth-authorization-server",
            &[("origin", "https://client.example.com")],
        )
        .await;
    assert_eq!(response.headers["access-control-allow-origin"], "*");
    let metadata = parse(&response);
    assert_eq!(metadata["issuer"], ISSUER);
    for endpoint in ["authorization", "token", "registration", "revocation"] {
        let url = metadata[format!("{endpoint}_endpoint")].as_str().unwrap();
        assert!(url.starts_with("http://localhost:4680/oauth/"), "{url}");
    }
    assert_eq!(
        metadata["code_challenge_methods_supported"],
        json!(["S256"])
    );
    assert_eq!(metadata["client_id_metadata_document_supported"], true);
    assert_eq!(
        metadata["authorization_response_iss_parameter_supported"],
        true
    );
}

#[tokio::test]
async fn a_user_allows_an_app_and_disconnects_it() {
    allow_and_disconnect(&mut setup().await).await;
}

/// The same with the restricted login that deployments run the App with.
#[tokio::test]
async fn row_security_lets_each_part_do_its_work() -> TestResult {
    let Some((admin_uri, _)) = privileged_fixture::services().await? else {
        return Ok(());
    };
    let postgres = PrivilegedDb::create(&admin_uri, "hot_oauth").await?;
    let outcome = tokio::spawn(restricted_flow(
        postgres.fixture_uri.clone(),
        postgres.runtime_uri.clone(),
    ))
    .await;
    postgres.destroy().await?;
    Ok(outcome?)
}

async fn restricted_flow(admin_uri: String, runtime_uri: String) {
    let connect = async |uri: String, enforce: bool| {
        let conf = hot::val!({"uri": uri, "schema": "hot", "rls": {"enforce": enforce}});
        hot::db::create_db_pool(&conf).await.unwrap()
    };
    let admin = connect(admin_uri, false).await;
    let runtime = connect(runtime_uri, true).await;
    let client = TestClient::new_with_db(runtime.clone(), conf()).await;
    let mut setup = prepare(client, admin).await;
    allow_and_disconnect(&mut setup).await;

    let DatabasePool::Postgres(admin) = &setup.admin else {
        unreachable!()
    };
    let grants = "SELECT COUNT(*) FROM hot.oauth_grant";
    let count = |pool: DatabasePool| async move {
        let DatabasePool::Postgres(pool) = &pool else {
            unreachable!()
        };
        sqlx::query_scalar::<_, i64>(grants)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    // What runs a customer's code can't see any of it.
    let environment = runtime.with_scope(DatabaseScope::Environment {
        org_id: setup.data.org_id,
        env_id: setup.data.env_id,
    });
    assert_eq!(count(environment).await, 0);
    assert_eq!(count(setup.auth_db()).await, 1);
    sqlx::query("UPDATE hot.oauth_grant SET revoked_at = now() - interval '2 days'")
        .execute(admin)
        .await
        .unwrap();
    let retention = runtime.with_scope(DatabaseScope::Maintenance {
        operation: MaintenanceOperation::Retention,
        org_id: None,
    });
    assert_eq!(OAuthGrant::cleanup(&retention).await.unwrap(), 1);
    assert_eq!(count(setup.auth_db()).await, 0);
}

async fn allow_and_disconnect(setup: &mut Setup) {
    let page = setup.open(&[]).await;
    page.assert_status(StatusCode::OK);
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");
    assert!(!page.body.contains("<b>App</b>"));
    for shown in ["client.example.com", "/billing", "chose the name"] {
        assert!(page.body.contains(shown), "{shown}");
    }

    let allowed = setup.answer("allow", &[]).await;
    assert!(allowed.is_redirect());
    assert!(allowed.location().unwrap().starts_with(CALLBACK));
    assert_eq!(param(&allowed, "state").unwrap(), "s&t=1");
    assert_eq!(param(&allowed, "iss").unwrap(), ISSUER);
    let (status, first) = setup.exchange(&param(&allowed, "code").unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["token_type"], "Bearer");
    assert_eq!(first["expires_in"], 3600);
    assert!(setup.is_live(&first["access_token"]).await);

    // A refresh token works once; a repeat right after gets the same answer.
    let refresh_token = first["refresh_token"].as_str().unwrap();
    let (status, second) = setup.refresh(refresh_token).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_ne!(second["refresh_token"], first["refresh_token"]);
    assert_eq!(
        setup.refresh(refresh_token).await.1["access_token"],
        second["access_token"]
    );
    assert!(setup.is_live(&first["access_token"]).await);
    assert!(setup.is_live(&second["access_token"]).await);

    let page = setup.client.get("/account/apps").await;
    page.assert_status(StatusCode::OK);
    assert!(page.body.contains(&format!("{}/billing", setup.services)));
    let disconnect = page
        .body
        .split('"')
        .find(|part| part.ends_with("/disconnect"))
        .expect("a disconnect form")
        .to_string();

    // Not for someone else to end.
    let other = setup.add_user("other@example.com", true).await;
    setup.client.login_as(&other);
    setup.client.post_form(&disconnect, &[]).await;
    assert!(setup.is_live(&second["access_token"]).await);

    let owner = setup.data.user_id;
    setup.client.login_as(&owner);
    setup.client.post_form(&disconnect, &[]).await;
    assert!(!setup.is_live(&second["access_token"]).await);
    let (status, error) = setup
        .refresh(second["refresh_token"].as_str().unwrap())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"], "invalid_grant");
}

/// Also for a client that has other addresses, on the web.
#[tokio::test]
async fn an_answer_that_stays_on_the_machine_comes_with_a_warning() {
    let mut setup = setup().await;
    let warning = "says it runs on this computer";
    for (redirect_uri, warned) in [(CALLBACK, false), ("http://127.0.0.1:5000/callback", true)] {
        let page = setup.open(&[("redirect_uri", redirect_uri)]).await;
        page.assert_status(StatusCode::OK);
        assert_eq!(page.body.contains(warning), warned, "{redirect_uri}");
    }
}

#[tokio::test]
async fn a_user_can_say_no() {
    let mut setup = setup().await;
    let denied = setup.answer("deny", &[]).await;
    assert_eq!(param(&denied, "error").unwrap(), "access_denied");
    assert_eq!(param(&denied, "iss").unwrap(), ISSUER);
    assert_eq!(param(&denied, "state").unwrap(), "s&t=1");
    assert_eq!(param(&denied, "code"), None);
}

#[tokio::test]
async fn a_request_from_an_unknown_client_goes_nowhere() {
    let mut setup = setup().await;
    let unknown = Uuid::now_v7().to_string();
    for replace in [
        ("client_id", ""),
        ("client_id", "nobody"),
        ("client_id", unknown.as_str()),
        ("client_id", "https://127.0.0.1/client.json"),
        ("redirect_uri", "https://client.example.com/callback"),
        ("redirect_uri", "https://evil.example.com/callback?from=hot"),
        ("redirect_uri", "notes://callback"),
    ] {
        for response in [
            setup.open(&[replace]).await,
            setup.answer("allow", &[replace]).await,
        ] {
            response.assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(response.location(), None, "{replace:?}");
        }
    }
    // Sent twice.
    let id = setup.client_id.clone();
    let path = format!("/oauth/authorize?client_id={id}&client_id={id}");
    let form = [("client_id", id.as_str()), ("client_id", id.as_str())];
    for page in [
        setup.client.get(&path).await,
        setup.client.post_form("/oauth/authorize", &form).await,
    ] {
        page.assert_status(StatusCode::BAD_REQUEST);
        assert!(page.body.contains("can&#39;t be read"), "{}", page.body);
    }
}

#[tokio::test]
async fn a_known_client_hears_what_is_wrong() {
    let mut setup = setup().await;
    for (replace, error) in [
        (("response_type", "token"), "unsupported_response_type"),
        (("code_challenge", ""), "invalid_request"),
        (("code_challenge", "short"), "invalid_request"),
        (("code_challenge_method", ""), "invalid_request"),
        (("code_challenge_method", "plain"), "invalid_request"),
        (("resource", ""), "invalid_target"),
    ] {
        for response in [
            setup.open(&[replace]).await,
            setup.answer("allow", &[replace]).await,
        ] {
            assert_eq!(
                param(&response, "error").as_deref(),
                Some(error),
                "{replace:?}"
            );
            assert_eq!(param(&response, "iss").unwrap(), ISSUER);
            assert_eq!(param(&response, "state").unwrap(), "s&t=1");
        }
    }
}

#[tokio::test]
async fn only_members_sign_in_and_only_where_a_tool_allows_it() {
    let mut setup = setup().await;
    let services = setup.services.clone();
    for resource in [
        format!("{services}/internal"),
        format!("{services}/missing"),
        format!("{services}/billing?a=b"),
        services.replace("4681", "9999") + "/billing",
        "https://mcp.example.com/mcp/billing".to_string(),
        "billing".to_string(),
    ] {
        let page = setup.open(&[("resource", &resource)]).await;
        page.assert_status(StatusCode::NOT_FOUND);
        let page = setup.answer("allow", &[("resource", &resource)]).await;
        page.assert_status(StatusCode::NOT_FOUND);
    }
    // Clients differ on a final slash.
    let slash = format!("{services}/billing/");
    let page = setup.open(&[("resource", &slash)]).await;
    page.assert_status(StatusCode::OK);

    let stranger = setup.add_user("stranger@example.com", false).await;
    setup.client.login_as(&stranger);
    for response in [setup.open(&[]).await, setup.answer("allow", &[]).await] {
        assert_eq!(param(&response, "code"), None);
        assert!(!response.status.is_success(), "{}", response.status);
    }

    // A member needs no other role, and loses the app with the membership.
    let member = setup.add_user("member@example.com", true).await;
    setup.client.login_as(&member);
    let code = setup.code().await;
    let (_, tokens) = setup.exchange(&code).await;
    let DatabasePool::Sqlite(pool) = setup.client.db().as_ref() else {
        unreachable!()
    };
    sqlx::query("UPDATE org_user SET active = 0 WHERE user_id = ?")
        .bind(member)
        .execute(pool)
        .await
        .unwrap();
    let (status, error) = setup
        .refresh(tokens["refresh_token"].as_str().unwrap())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"], "invalid_grant");
}

#[tokio::test]
async fn a_code_needs_its_verifier_client_and_address_and_works_once() {
    let mut setup = setup().await;
    let code = setup.code().await;
    let good = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("code_verifier", VERIFIER),
        ("redirect_uri", CALLBACK),
    ];
    let other_client = Uuid::now_v7().to_string();
    let other_service = format!("{}/internal", setup.services);
    for (replace, error) in [
        (("grant_type", "password"), "unsupported_grant_type"),
        (("grant_type", ""), "invalid_request"),
        (("code", ""), "invalid_request"),
        (("code", "oc_nothing"), "invalid_grant"),
        (("code_verifier", ""), "invalid_request"),
        (("code_verifier", CHALLENGE), "invalid_grant"),
        (("client_id", other_client.as_str()), "invalid_grant"),
        (
            ("redirect_uri", "https://client.example.com/"),
            "invalid_grant",
        ),
        (("resource", other_service.as_str()), "invalid_target"),
    ] {
        let mut form = good.to_vec();
        form.retain(|(name, _)| *name != replace.0);
        if !replace.1.is_empty() {
            form.push(replace);
        }
        let (status, body) = setup.token(&form).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{replace:?}");
        assert_eq!(body["error"], error, "{replace:?}: {body}");
    }

    let (status, tokens) = setup.exchange(&code).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    // A second use means someone else has the code, so the tokens end too.
    let (status, body) = setup.exchange(&code).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");
    assert!(!setup.is_live(&tokens["access_token"]).await);
}

#[tokio::test]
async fn a_client_can_give_up_its_tokens() {
    let mut setup = setup().await;
    let code = setup.code().await;
    let (_, tokens) = setup.exchange(&code).await;
    let token = tokens["access_token"].as_str().unwrap();
    let client_id = setup.client_id.clone();
    for (token, client_id, live) in [
        (token, "someone-else", true),
        ("unknown", client_id.as_str(), true),
        (token, client_id.as_str(), false),
    ] {
        setup
            .client
            .post_form(
                "/oauth/revoke",
                &[("token", token), ("client_id", client_id)],
            )
            .await
            .assert_status(StatusCode::OK);
        assert_eq!(setup.is_live(&tokens["access_token"]).await, live);
    }
}

#[tokio::test]
async fn registration_needs_an_address_hot_can_use() {
    let setup = setup().await;
    for (body, error) in [
        (
            json!({"redirect_uris": []}).to_string(),
            "invalid_redirect_uri",
        ),
        (
            json!({"redirect_uris": ["notes://callback", "http://example.com/"]}).to_string(),
            "invalid_redirect_uri",
        ),
        ("{".to_string(), "invalid_client_metadata"),
    ] {
        let response = send_json(&setup.client, "/oauth/register", body).await;
        response.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(parse(&response)["error"], error);
    }
    // Without `refresh_token` it gets none, and the user a warning.
    let body = json!({"redirect_uris": ["http://localhost:1/callback"]}).to_string();
    let response = send_json(&setup.client, "/oauth/register", body).await;
    assert_eq!(response.headers["access-control-allow-origin"], "*");
    let client = parse(&response);
    assert_eq!(client["grant_types"], json!(["authorization_code"]));
    let mut setup = setup;
    setup.client_id = client["client_id"].as_str().unwrap().to_string();
    let callback = "http://localhost:52001/callback";
    let page = setup.open(&[("redirect_uri", callback)]).await;
    page.assert_status(StatusCode::OK);
    assert!(page.body.contains("runs on this computer"));
    let allowed = setup.answer("allow", &[("redirect_uri", callback)]).await;
    let code = param(&allowed, "code").unwrap();
    let (status, tokens) = setup
        .token(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("code_verifier", VERIFIER),
        ])
        .await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    assert!(tokens.get("refresh_token").is_none());
}

/// Another site can open the consent page, but not answer it.
#[tokio::test]
async fn another_site_cannot_answer_for_the_user() {
    let mut setup = setup().await;
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(setup.request(&[]))
        .append_pair("decision", "allow")
        .finish();
    for site in ["cross-site", "same-site"] {
        let request = Request::post("/oauth/authorize")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                header::COOKIE,
                setup.client.cookies().header_value().unwrap(),
            )
            .header("sec-fetch-site", site)
            .body(Body::from(form.clone()))
            .unwrap();
        let response = setup.client.app.send(request).await;
        response.assert_status(StatusCode::FORBIDDEN);
    }

    // Signed out, the user signs in first and then comes back.
    setup.client.clear_cookies();
    let response = setup.open(&[]).await;
    if response.is_redirect() {
        let location = response.location().unwrap();
        assert!(
            location.starts_with("/signin?next=%2Foauth%2Fauthorize"),
            "{location}"
        );
    } else {
        // Local development signs in by itself.
        response.assert_status(StatusCode::OK);
    }
}
