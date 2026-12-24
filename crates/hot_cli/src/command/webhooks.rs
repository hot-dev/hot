//! `hot webhooks`: list webhook URLs (local-only).

use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use hot::db::WebhookWithProject;
use hot::val::Val;

/// Where a running `hot dev` leaves its API's address for this directory.
const DEV_API_URL_PATH: &str = ".hot/run/dev-api-url";

/// Leave the address of the API that `hot dev` is starting.
pub(crate) fn record_dev_api_url(url: &str) {
    let path = Path::new(DEV_API_URL_PATH);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, url));
    if let Err(e) = written {
        tracing::debug!("Could not record the API's address: {e}");
    }
}

pub(crate) fn forget_dev_api_url() {
    std::fs::remove_file(DEV_API_URL_PATH).ok();
}

/// The address a `hot dev` in this directory left, if its API answers there.
/// One that was killed leaves its address behind.
fn running_dev_api_url() -> Option<String> {
    let url = std::fs::read_to_string(DEV_API_URL_PATH).ok()?;
    answers(&url).then_some(url)
}

fn answers(url: &str) -> bool {
    let addresses = reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.socket_addrs(|| None).ok())
        .unwrap_or_default();
    addresses
        .iter()
        .any(|a| TcpStream::connect_timeout(a, Duration::from_millis(300)).is_ok())
}

/// Where webhooks are called: `HOT_API_URL`, or the running `hot dev`, or
/// what the configuration says.
fn webhook_api_url(conf: &Val, chosen: bool, running: impl FnOnce() -> Option<String>) -> String {
    let running = if chosen { None } else { running() };
    running.unwrap_or_else(|| hot::env::api_url(conf))
}

pub(crate) async fn run_webhooks(
    project: Option<&str>,
    conf: &Val,
    local: bool,
) -> Result<(), String> {
    if !local {
        return Err("Listing webhooks via API is not yet implemented.\n\
             Use --local to list the webhooks in your local database. For Hot Cloud, \
             copy the URL from the Webhooks page in Hot App."
            .to_string());
    }

    let db = crate::profile::create_cli_db_pool(conf)
        .await
        .map_err(|e| format!("Failed to connect to database: {}", e))?;
    let (_, env, org) = crate::profile::resolve_cli_environment(&db, conf).await?;
    let mut webhooks = hot::db::Webhook::get_by_env(&db, &env.env_id)
        .await
        .map_err(|e| format!("Failed to get webhooks: {}", e))?;
    if let Some(project) = project {
        webhooks.retain(|webhook| webhook.project_name == project);
    }

    if webhooks.is_empty() {
        match project {
            Some(project) => println!("No webhooks found for project '{}'", project),
            None => println!("No webhooks found in environment '{}'", env.name),
        }
        println!("A webhook is listed once `hot dev` or `hot deploy --local` has deployed it.");
        return Ok(());
    }

    let chosen = std::env::var_os("HOT_API_URL").is_some();
    let api_url = webhook_api_url(conf, chosen, running_dev_api_url);
    // The URLs hold secret tokens: print them, never log them.
    println!("Webhooks in environment '{}':", env.name);
    println!();
    print!(
        "{}",
        webhooks_table(&webhooks, &api_url, &org.slug, &env.name)
    );
    Ok(())
}

/// One line per webhook. The URL is last and whole, so it can be copied.
fn webhooks_table(
    webhooks: &[WebhookWithProject],
    api_url: &str,
    org_slug: &str,
    env_name: &str,
) -> String {
    let mut rows = vec![["PROJECT", "FUNCTION", "AUTH", "METHOD", "URL"].map(String::from)];
    rows.extend(webhooks.iter().map(|webhook| {
        [
            webhook.project_name.clone(),
            format!("{}/{}", webhook.ns, webhook.var),
            webhook.auth_mode().to_string(),
            webhook.method.clone(),
            webhook.url(api_url, org_slug, env_name),
        ]
    }));
    let width = |column: usize| rows.iter().map(|row| row[column].len()).max().unwrap_or(0);
    let widths = [width(0), width(1), width(2), width(3)];
    let mut table = String::new();
    for [project, function, auth, method, url] in &rows {
        table.push_str(&format!(
            "{project:<0$}  {function:<1$}  {auth:<2$}  {method:<3$}  {url}\n",
            widths[0], widths[1], widths[2], widths[3],
        ));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    fn webhook(service: &str, path: &str, var: &str, auth: Option<&str>) -> WebhookWithProject {
        WebhookWithProject {
            webhook_id: "01234567-89ab-7cde-8f01-23456789abcd".parse().unwrap(),
            build_id: uuid::Uuid::now_v7(),
            service: service.to_string(),
            path: path.to_string(),
            method: "POST".to_string(),
            ns: "::my-app::leads".to_string(),
            var: var.to_string(),
            name: var.to_string(),
            description: None,
            meta: auth.map(|auth| serde_json::json!({"webhook": {"auth": auth}})),
            file: None,
            line: None,
            column: None,
            position: None,
            project_id: uuid::Uuid::now_v7(),
            project_name: "my-app".to_string(),
        }
    }

    #[test]
    fn an_address_counts_only_while_something_answers_there() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        assert!(answers(&url));
        assert!(answers(&format!("{url}/")));
        assert!(answers(&url.replace("http://", "https://")));
        drop(listener);
        assert!(!answers(&url));
        assert!(!answers("not an address"));
    }

    #[test]
    fn a_chosen_address_wins_over_the_running_one() {
        let running = || Some("http://localhost:9999".to_string());
        let url = |chosen| webhook_api_url(&Val::Null, chosen, running);
        assert_eq!(url(false), "http://localhost:9999");
        assert_eq!(url(true), hot::env::api_url(&Val::Null));
    }

    #[test]
    fn each_line_ends_in_a_whole_url() {
        let table = webhooks_table(
            &[
                webhook("leads", "/new", "new-lead", None),
                webhook("crm", "/sync/all", "sync", Some("required")),
            ],
            "http://localhost:4681/",
            "local",
            "development",
        );
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(
            lines[1],
            "my-app   ::my-app::leads/new-lead  none      POST    \
             http://localhost:4681/webhook/local/development/leads/new/23456789abcd"
        );
        assert_eq!(
            lines[2],
            "my-app   ::my-app::leads/sync      required  POST    \
             http://localhost:4681/webhook/local/development/crm/sync/all/23456789abcd"
        );
        // The heading's columns line up with the rows'.
        assert_eq!(lines[0].find("URL"), lines[1].find("http"));
    }
}
