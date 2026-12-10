//! Run only inside scripts/tests/service-v2-smoke.py's isolated namespaces.
use std::{borrow::Cow, path::PathBuf, time::Duration};

use nyanpasu_ipc::{
    api::{core::start::CoreStartReq, status::CoreState},
    client::shortcuts::Client,
};
use nyanpasu_utils::core::{ClashCoreType, CoreType};

#[path = "../src/enhance/safety.rs"]
mod config_safety;
#[path = "../src/core/service/config.rs"]
mod managed_config;

async fn service_data(route: &str) -> serde_json::Value {
    let request = axum::http::Request::get(route)
        .body(axum::body::Body::empty())
        .unwrap();
    let response = nyanpasu_ipc::client::send_request(nyanpasu_ipc::SERVICE_PLACEHOLDER, request)
        .await
        .unwrap()
        .cast_body::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(response["code"], "Ok");
    response["data"].clone()
}

#[test]
#[ignore = "requires the isolated service-v2 smoke harness"]
fn packaged_core_preserves_fake_ip_across_restart() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = temp.path().join("generated.json");
    let original = serde_yaml::from_str("ipv6: true\ndns: {enable: true, ipv6: true, enhanced-mode: fake-ip, fake-ip-range: 198.19.0.1/24, fake-ip-range6: 'fd12:3456::1/64', nameserver: ['udp://127.0.0.1:9']}\nproxies: [{name: local-https, type: http, server: 127.0.0.1, port: 1}]\nrules: ['IP-CIDR6,fc00::/7,DIRECT,no-resolve', 'MATCH,local-https']").unwrap();
    let generated = config_safety::apply(original, true).unwrap();
    std::fs::write(&fixture, serde_json::to_string(&generated).unwrap()).unwrap();
    assert!(
        std::process::Command::new("python3")
            .arg(std::env::var_os("NYANPASU_FAKEIP_SMOKE_SCRIPT").unwrap())
            .arg(fixture)
            .arg(std::env::var_os("NYANPASU_COMPAT_MIHOMO").unwrap())
            .status()
            .unwrap()
            .success()
    );
}

#[tokio::test]
#[ignore = "requires the isolated service-v2 smoke harness"]
async fn packaged_service_accepts_existing_desktop_client() {
    assert_eq!(std::env::var("NYANPASU_ISOLATED_SMOKE").as_deref(), Ok("1"));
    let config = PathBuf::from(std::env::var_os("NYANPASU_COMPAT_CONFIG").unwrap());
    let controller = std::env::var("NYANPASU_COMPAT_CONTROLLER").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../../manifest/version.json")).unwrap();
    let client = Client::service_default();
    let status = client.status().await.unwrap();
    assert_eq!(
        status.version.trim_start_matches('v'),
        manifest["service"]["version"]
            .as_str()
            .unwrap()
            .trim_start_matches('v')
    );
    assert!(matches!(status.core_infos.state, CoreState::Stopped(_)));

    // Exercise production generation defaults rather than a manually added profile.
    let initial: serde_yaml::Mapping =
        serde_yaml::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    let generated = config_safety::apply(initial, true).unwrap();
    std::fs::write(&config, serde_json::to_string(&generated).unwrap()).unwrap();

    let core_type = CoreType::Clash(ClashCoreType::Mihomo);
    client
        .start_core(&CoreStartReq {
            core_type: Cow::Borrowed(&core_type),
            config_file: Cow::Borrowed(&config),
        })
        .await
        .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut ready = false;
    for _ in 0..100 {
        if let Ok(response) = http.get(format!("{controller}/version")).send().await
            && response.status().is_success()
        {
            let version: serde_json::Value = response.json().await.unwrap();
            assert_eq!(version["version"], manifest["latest"]["mihomo"]);
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "the new service must expose the core's HTTP API");
    assert!(matches!(
        client.status().await.unwrap().core_infos.state,
        CoreState::Running
    ));

    // The desktop must update the manager's durable snapshot, not just the HTTP API.
    let mut payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    payload["unified-delay"] = true.into();
    let before = service_data("/v2/core/status").await;
    managed_config::reconcile(&core_type, payload.to_string())
        .await
        .unwrap();
    let after = service_data("/v2/core/status").await;
    assert_ne!(before["revision"], after["revision"]);
    let effective = service_data("/v2/core/effective-config").await;
    let durable: serde_yaml::Value =
        serde_yaml::from_str(effective["config"].as_str().unwrap()).unwrap();
    assert_eq!(durable["unified-delay"], true);
    assert_eq!(durable["profile"]["store-fake-ip"], true);
    let applied: serde_json::Value = http
        .get(format!("{controller}/configs"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(applied["unified-delay"], true);

    // A rejected candidate must neither commit its source nor expose its contents.
    let error = managed_config::reconcile(
        &core_type,
        "proxies: invalid\npassword: secret-regression-marker\n".into(),
    )
    .await
    .unwrap_err();
    assert!(!format!("{error:#}").contains("secret-regression-marker"));
    assert_eq!(
        service_data("/v2/core/status").await["revision"],
        after["revision"]
    );

    // Kill only the isolated child. Automatic recovery must keep the new snapshot.
    let old_pid = after["detail"]["Running"]["pid"].as_u64().unwrap();
    assert!(old_pid > 1);
    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", &old_pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let mut recovered = false;
    for _ in 0..100 {
        let status = service_data("/v2/core/status").await;
        if status["state"] == "Running"
            && status["detail"]["Running"]["pid"].as_u64() != Some(old_pid)
            && let Ok(response) = http.get(format!("{controller}/configs")).send().await
            && response.status().is_success()
        {
            let restored: serde_json::Value = response.json().await.unwrap();
            if restored["unified-delay"] == true {
                recovered = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        recovered,
        "automatic service recovery must retain the accepted config"
    );

    client.stop_core().await.unwrap();
    for _ in 0..100 {
        if matches!(
            client.status().await.unwrap().core_infos.state,
            CoreState::Stopped(_)
        ) {
            assert!(
                managed_config::reconcile(&core_type, payload.to_string())
                    .await
                    .is_err()
            );
            assert!(matches!(
                client.status().await.unwrap().core_infos.state,
                CoreState::Stopped(_)
            ));
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the desktop's stop request must stop the new service's core");
}
