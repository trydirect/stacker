// use std::fs;
// use std::collections::HashMap;
use docker_compose_types::ComposeVolume;

mod common;
use stacker::forms::project::DockerImage;
// use stacker::helpers::project::dctypes::{ComposeVolume, SingleValue};
use stacker::forms::project::Volume;

use tokio::sync::OnceCell;

#[allow(dead_code)]
static APP_CONFIG: OnceCell<common::TestAppConfig> = OnceCell::const_new();

#[allow(dead_code)]
async fn app() -> common::TestApp {
    common::get_or_init_app_fresh(&APP_CONFIG)
        .await
        .expect("Failed to start test app")
}

/// Docker Hub credentials for the tests that need a real login.
///
/// Read from `TEST_DOCKERHUB_USERNAME` / `TEST_DOCKERHUB_TOKEN` (the test
/// counterparts of the `DOCKERHUB_USERNAME` / `DOCKERHUB_TOKEN` the Docker Hub
/// connector reads). The username is also the namespace of the private repo
/// checked, `TEST_DOCKERHUB_PRIVATE_REPO` (default `nginx-waf`).
///
/// Missing credentials fail the test: these tests are `#[ignore]`d, so
/// whoever runs them asked for a real Docker Hub check, and passing without
/// one would report a check that never happened.
struct DockerHubTestCreds {
    username: String,
    token: String,
    private_repo: String,
}

fn dockerhub_test_creds() -> DockerHubTestCreds {
    fn required(name: &str) -> String {
        match std::env::var(name) {
            Ok(value) if !value.trim().is_empty() => value,
            _ => panic!(
                "{name} is not set: set TEST_DOCKERHUB_USERNAME and TEST_DOCKERHUB_TOKEN \
                 (a Docker Hub user and an access token or password) to run this test"
            ),
        }
    }
    DockerHubTestCreds {
        username: required("TEST_DOCKERHUB_USERNAME"),
        token: required("TEST_DOCKERHUB_TOKEN"),
        private_repo: std::env::var("TEST_DOCKERHUB_PRIVATE_REPO")
            .ok()
            .filter(|repo| !repo.trim().is_empty())
            .unwrap_or_else(|| "nginx-waf".to_string()),
    }
}
//  Unit Test

// #[test]
// fn test_deserialize_project_web() {
//
//     let body_str = fs::read_to_string("./tests/web-item.json").unwrap();
//     // let form:serde_json::Value = serde_json::from_str(&body_str).unwrap();
//     let form:App = serde_json::from_str(&body_str).unwrap();
//     println!("{:?}", form);
//     // {
//     //     Ok(f) => {
//     //         f
//     //     }
//     //     Err(_err) => {
//     //         let msg = format!("Invalid data. {:?}", _err);
//     //         return JsonResponse::<ProjectForm>::build().bad_request(msg);
//     //     }
//     // };
//     //
//     // assert_eq!(result, 12);
// }
// #[test]
// fn test_deserialize_project() {
//
//     let body_str = fs::read_to_string("./tests/custom-project-payload-11.json").unwrap();
//     let form = serde_json::from_str::<ProjectForm>(&body_str).unwrap();
//     println!("{:?}", form);
//     // @todo assert required data
//
//     // {
//     //     Ok(f) => {
//     //         f
//     //     }
//     //     Err(_err) => {
//     //         let msg = format!("Invalid data. {:?}", _err);
//     //         return JsonResponse::<ProjectForm>::build().bad_request(msg);
//     //     }
//     // };
//     //
//     // assert_eq!(result, 12);
//
//     // let form:Environment = serde_json::from_str(&body_str).unwrap();
//     // let form:Vec<HashMap<String, String>> = serde_json::from_str(&body_str).unwrap();
//     // println!("{:?}", form);
// }

#[tokio::test]
#[ignore = "requires real DockerHub credentials (DOCKER_PASSWORD); run manually with --include-ignored"]
async fn test_docker_hub_successful_login() {
    // Neither test needs the API server or its database: they only talk to
    // Docker Hub, so they no longer spawn the app (whose absence used to make
    // them return early as passed).
    let creds = dockerhub_test_creds();
    let di = DockerImage {
        dockerhub_user: Some(creds.username),
        dockerhub_name: Some(creds.private_repo),
        dockerhub_image: None,
        dockerhub_password: Some(creds.token),
        dockerhub_tag: None,
    };
    let hub = stacker::helpers::DockerHub::try_from(&di).expect("valid Docker Hub image");
    let token = hub.login().await.expect("Docker Hub login should succeed");
    assert!(
        !token.is_empty(),
        "Docker Hub login returned an empty token"
    );
}

#[tokio::test]
#[ignore = "requires real DockerHub credentials (DOCKER_PASSWORD); run manually with --include-ignored"]
async fn test_docker_private_exists() {
    let creds = dockerhub_test_creds();
    let di = DockerImage {
        dockerhub_user: Some(creds.username),
        dockerhub_name: Some(creds.private_repo),
        dockerhub_image: None,
        dockerhub_password: Some(creds.token),
        dockerhub_tag: None,
    };
    assert!(di.is_active().await.unwrap());
}

#[tokio::test]
async fn test_public_repo_is_accessible() {
    if common::spawn_app().await.is_none() {
        return;
    } // server
    let di = DockerImage {
        dockerhub_user: Some(String::from("")),
        dockerhub_name: Some(String::from("nginx")),
        dockerhub_image: None,
        dockerhub_password: Some(String::from("")),
        dockerhub_tag: None,
    };
    assert!(di.is_active().await.unwrap());
}
#[tokio::test]
async fn test_docker_non_existent_repo() {
    if common::spawn_app().await.is_none() {
        return;
    } // server
    let di = DockerImage {
        dockerhub_user: Some(String::from("trydirect")), //namespace
        dockerhub_name: Some(String::from("nonexistent")), //repo
        dockerhub_image: None, // namesps/reponame:tag full docker image string
        dockerhub_password: Some(String::from("")),
        dockerhub_tag: None,
    };
    println!("{}", di.is_active().await.unwrap());
    assert!(!di.is_active().await.unwrap());
}

#[tokio::test]
async fn test_docker_non_existent_repo_empty_namespace() {
    if common::spawn_app().await.is_none() {
        return;
    } // server
    let di = DockerImage {
        dockerhub_user: Some(String::from("")),            //namespace
        dockerhub_name: Some(String::from("nonexistent")), //repo
        dockerhub_image: None, // namesps/reponame:tag full docker image string
        dockerhub_password: Some(String::from("")),
        dockerhub_tag: None,
    };
    assert!(di.is_active().await.unwrap());
}

#[tokio::test]
async fn test_docker_named_volume() {
    let volume = Volume {
        host_path: Some("flask-data".to_owned()),
        container_path: Some("/var/www/flaskdata".to_owned()),
    };

    let cv: ComposeVolume = (&volume).into();
    println!("ComposeVolume: {:?}", cv);
    println!("{:?}", cv.driver_opts);
    assert_eq!(Some("flask-data".to_string()), cv.name);
    assert!(cv.driver.is_none());
    assert!(cv.driver_opts.is_empty());
}
