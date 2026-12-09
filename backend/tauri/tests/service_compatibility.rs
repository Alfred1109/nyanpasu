//! Run only inside scripts/tests/service-v2-smoke.py's isolated namespaces.
use std::{borrow::Cow, path::PathBuf, time::Duration};

use nyanpasu_ipc::{
    api::{core::start::CoreStartReq, status::CoreState},
    client::shortcuts::Client,
};
use nyanpasu_utils::core::{ClashCoreType, CoreType};

#[tokio::test]
#[ignore = "requires the isolated service-v2 smoke harness"]
async fn packaged_service_accepts_existing_desktop_client() {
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

    // Exercise the same payload-based hot reload used by the customized desktop.
    let mut payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    payload["unified-delay"] = true.into();
    http.put(format!("{controller}/configs?force=true"))
        .json(&serde_json::json!({ "payload": payload.to_string() }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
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

    client.stop_core().await.unwrap();
    for _ in 0..100 {
        if matches!(
            client.status().await.unwrap().core_infos.state,
            CoreState::Stopped(_)
        ) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the desktop's stop request must stop the new service's core");
}
