mod common;

/// The scraper's bearer token is not a user token: the authentication
/// middleware must leave it to the metrics handlers instead of rejecting the
/// request, and the handlers must refuse a missing or wrong token.
#[tokio::test]
async fn metrics_token_gates_scrapes_through_the_full_stack() {
    let app = match common::spawn_app().await {
        Some(app) => app,
        None => return,
    };
    std::env::set_var("METRICS_TOKEN", "scrape-me");
    let client = reqwest::Client::new();

    for path in ["/metrics", "/health_check/metrics"] {
        let url = format!("{}{}", app.address, path);

        let anonymous = client.get(&url).send().await.expect("request");
        assert_eq!(anonymous.status().as_u16(), 401, "{path} without token");

        let wrong = client
            .get(&url)
            .bearer_auth("wrong")
            .send()
            .await
            .expect("request");
        assert_eq!(wrong.status().as_u16(), 401, "{path} with wrong token");

        let scraper = client
            .get(&url)
            .bearer_auth("scrape-me")
            .send()
            .await
            .expect("request");
        assert_eq!(scraper.status().as_u16(), 200, "{path} with token");
    }

    std::env::remove_var("METRICS_TOKEN");
}
