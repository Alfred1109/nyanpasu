use super::api;
use crate::{
    config::{Config, ConfigType, nyanpasu::ClashCore},
    core::{handle::Handle, logger::Logger},
    log_err,
    utils::dirs,
};
use anyhow::{Context, Result, bail};
use camino::Utf8PathBuf;
#[cfg(target_os = "macos")]
use nyanpasu_ipc::api::network::set_dns::NetworkSetDnsReq;
use nyanpasu_ipc::{
    api::{core::start::CoreStartReq, status::CoreState},
    utils::get_current_ts,
};
use nyanpasu_utils::{
    core::{
        CommandEvent,
        instance::{CoreInstance, CoreInstanceBuilder},
    },
    runtime::{block_on, spawn},
};
use once_cell::sync::OnceCell;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::{
    borrow::Cow,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::time::sleep;
use tracing_attributes::instrument;

async fn wait_for_clash_api_ready(max_attempts: usize, delay: Duration) -> Result<()> {
    let client_info = { Config::clash().latest().get_client_info() };
    let url = format!("http://{}/version", client_info.server);
    let client = reqwest::ClientBuilder::new().no_proxy().build()?;

    for attempt in 0..max_attempts {
        let mut request = client.get(&url);
        if let Some(secret) = &client_info.secret {
            request = request.bearer_auth(secret);
        }

        match request.send().await {
            Ok(response) if response.status().is_success() => {
                tracing::info!(
                    "clash api became ready after {} checks at {}",
                    attempt + 1,
                    client_info.server
                );
                return Ok(());
            }
            Ok(response) => {
                tracing::debug!(
                    "clash api readiness check {} returned {}",
                    attempt + 1,
                    response.status()
                );
            }
            Err(error) => {
                tracing::debug!(
                    "clash api readiness check {} failed for {}: {}",
                    attempt + 1,
                    client_info.server,
                    error
                );
            }
        }

        tokio::time::sleep(delay).await;
    }

    anyhow::bail!(
        "clash api did not become ready in time at {}",
        client_info.server
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum RunType {
    /// Run as child process directly
    Normal,
    /// Run by Nyanpasu Service via a ipc call
    Service,
    // TODO: Not implemented yet
    /// Run as elevated process, if profile advice to run as elevated
    Elevated,
}

impl Default for RunType {
    fn default() -> Self {
        let enable_service = {
            *Config::verge()
                .latest()
                .enable_service_mode
                .as_ref()
                .unwrap_or(&false)
        };
        if enable_service && crate::core::service::ipc::get_ipc_state().is_connected() {
            tracing::info!("run core as service");
            RunType::Service
        } else {
            tracing::info!("run core as child process");
            RunType::Normal
        }
    }
}

#[derive(Debug)]
enum Instance {
    Child {
        child: Mutex<Arc<CoreInstance>>,
        stated_changed_at: Arc<AtomicI64>,
        kill_flag: Arc<AtomicBool>,
    },
    Service {
        config_path: PathBuf,
        core_type: nyanpasu_utils::core::CoreType,
    },
}

impl Instance {
    pub fn try_new(run_type: RunType) -> Result<Self> {
        let core_type: nyanpasu_utils::core::CoreType = {
            (Config::verge()
                .latest()
                .clash_core
                .as_ref()
                .unwrap_or(&ClashCore::ClashPremium))
            .into()
        };
        let data_dir = camino::Utf8PathBuf::from_path_buf(dirs::app_data_dir()?)
            .map_err(|e| anyhow::anyhow!("failed to convert data dir to utf8 path: {:?}", e))?;
        let binary = camino::Utf8PathBuf::from_path_buf(find_binary_path(&core_type)?)
            .map_err(|e| anyhow::anyhow!("failed to convert binary path to utf8 path: {:?}", e))?;
        let config_path = camino::Utf8PathBuf::from_path_buf(Config::generate_file(
            ConfigType::Run,
        )?)
        .map_err(|e| anyhow::anyhow!("failed to convert config path to utf8 path: {:?}", e))?;
        let pid_path = camino::Utf8PathBuf::from_path_buf(dirs::clash_pid_path()?)
            .map_err(|e| anyhow::anyhow!("failed to convert pid path to utf8 path: {:?}", e))?;
        match run_type {
            RunType::Normal => {
                let instance = Arc::new(
                    CoreInstanceBuilder::default()
                        .core_type(core_type)
                        .app_dir(data_dir)
                        .binary_path(binary)
                        .config_path(config_path.clone())
                        .pid_path(pid_path)
                        .build()?,
                );
                Ok(Instance::Child {
                    child: Mutex::new(instance),
                    kill_flag: Arc::new(AtomicBool::new(false)),
                    stated_changed_at: Arc::new(AtomicI64::new(get_current_ts())),
                })
            }
            RunType::Service => Ok(Instance::Service {
                config_path: config_path.into(),
                core_type,
            }),
            RunType::Elevated => {
                // TODO: Implement elevated mode when needed
                // For now, fallback to normal mode for safety
                tracing::warn!("Elevated mode not implemented yet, falling back to normal mode");
                let instance = Arc::new(
                    CoreInstanceBuilder::default()
                        .core_type(core_type)
                        .app_dir(data_dir)
                        .binary_path(binary)
                        .config_path(config_path.clone())
                        .pid_path(pid_path)
                        .build()?,
                );
                Ok(Instance::Child {
                    child: Mutex::new(instance),
                    kill_flag: Arc::new(AtomicBool::new(false)),
                    stated_changed_at: Arc::new(AtomicI64::new(get_current_ts())),
                })
            }
        }
    }

    pub fn run_type(&self) -> RunType {
        match self {
            Instance::Child { .. } => RunType::Normal,
            Instance::Service { .. } => RunType::Service,
        }
    }

    pub async fn start(&self) -> Result<()> {
        match self {
            Instance::Child {
                child,
                kill_flag,
                stated_changed_at,
            } => {
                let instance = {
                    let child = child.lock();
                    child.clone()
                };
                let (is_premium, core_type) = {
                    let child = child.lock();
                    (
                        matches!(
                            child.core_type,
                            nyanpasu_utils::core::CoreType::Clash(
                                nyanpasu_utils::core::ClashCoreType::ClashPremium
                            )
                        ),
                        child.core_type.clone(),
                    )
                };
                let (tx, mut rx) = tokio::sync::mpsc::channel::<anyhow::Result<()>>(1); // use mpsc channel just to avoid type moved error, though it never fails
                let stated_changed_at = stated_changed_at.clone();
                let kill_flag = kill_flag.clone();
                // This block below is to handle the stdio from the core process
                tokio::spawn(async move {
                    match instance.run().await {
                        Ok((_, mut rx)) => {
                            kill_flag.store(false, Ordering::Release); // reset kill flag
                            let mut err_buf: Vec<String> = Vec::with_capacity(6);
                            loop {
                                if let Some(event) = rx.recv().await {
                                    match event {
                                        CommandEvent::Stdout(line) => {
                                            if is_premium {
                                                let log = api::parse_log(line.clone());
                                                log::info!(target: "app", "[{core_type}]: {log}");
                                            } else {
                                                log::info!(target: "app", "[{core_type}]: {line}");
                                            }
                                            Logger::global().set_log(line);
                                        }
                                        CommandEvent::Stderr(line) => {
                                            log::error!(target: "app", "[{core_type}]: {line}");
                                            err_buf.push(line.clone());
                                            Logger::global().set_log(line);
                                        }
                                        CommandEvent::Error(e) => {
                                            log::error!(target: "app", "[{core_type}]: {e}");

                                            let err = anyhow::anyhow!(format!(
                                                "{}\n{}",
                                                e,
                                                err_buf.join("\n")
                                            ));
                                            Logger::global().set_log(e.clone());
                                            let _ = tx.send(Err(err)).await;
                                            stated_changed_at
                                                .store(get_current_ts(), Ordering::Relaxed);
                                            break;
                                        }
                                        CommandEvent::Terminated(status) => {
                                            log::error!(
                                                target: "app",
                                                "core terminated with status: {status:?}"
                                            );
                                            stated_changed_at
                                                .store(get_current_ts(), Ordering::Relaxed);
                                            if status.code != Some(0)
                                                || !matches!(status.signal, Some(9) | Some(15))
                                            {
                                                let err = anyhow::anyhow!(format!(
                                                    "core terminated with status: {:?}\n{}",
                                                    status,
                                                    err_buf.join("\n")
                                                ));
                                                tracing::error!("{}\n{}", err, err_buf.join("\n"));
                                                if tx.send(Err(err)).await.is_err()
                                                    && !kill_flag.load(Ordering::Acquire)
                                                {
                                                    std::thread::spawn(move || {
                                                        block_on(async {
                                                            tracing::info!(
                                                                "Trying to recover core."
                                                            );
                                                            let _ = CoreManager::global()
                                                                .recover_core()
                                                                .await;
                                                        });
                                                    });
                                                }
                                            }
                                            break;
                                        }
                                        CommandEvent::DelayCheckpointPass => {
                                            tracing::debug!("delay checkpoint pass");
                                            stated_changed_at
                                                .store(get_current_ts(), Ordering::Relaxed);
                                            tx.send(Ok(())).await.unwrap();
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            spawn(async move {
                                tx.send(Err(err.into())).await.unwrap();
                            });
                        }
                    }
                });
                rx.recv().await.unwrap()?;
                Ok(())
            }
            Instance::Service {
                config_path,
                core_type,
            } => {
                let payload = CoreStartReq {
                    config_file: Cow::Borrowed(config_path),
                    core_type: Cow::Borrowed(core_type),
                };
                let start_result = nyanpasu_ipc::client::shortcuts::Client::service_default()
                    .start_core(&payload)
                    .await;

                match start_result {
                    Ok(()) => {}
                    Err(err)
                        if err
                            .to_string()
                            .to_lowercase()
                            .contains("core is already running") =>
                    {
                        tracing::info!(
                            "service core is already running; reusing the existing instance"
                        );
                    }
                    Err(err) => return Err(err.into()),
                }

                // Wait for the service-side core to actually report `Running`.
                // Otherwise the UI may switch to service mode while the Clash API
                // is still unavailable, causing dashboard/proxies pages to show
                // empty data until another recovery path kicks in.
                for attempt in 0..20 {
                    let status = nyanpasu_ipc::client::shortcuts::Client::service_default()
                        .status()
                        .await;

                    if matches!(
                        status.as_ref().map(|info| &info.core_infos.state),
                        Ok(nyanpasu_ipc::api::status::CoreState::Running)
                    ) {
                        tracing::info!(
                            "service core reported running after {} checks",
                            attempt + 1
                        );
                        return Ok(());
                    }

                    tokio::time::sleep(Duration::from_millis(250)).await;
                }

                anyhow::bail!("service core did not reach running state in time");
            }
        }
    }

    pub async fn stop(&self) -> Result<()> {
        let state = self.state().await;
        match self {
            Instance::Child {
                child,
                stated_changed_at,
                kill_flag,
            } => {
                if matches!(state.as_ref(), CoreState::Stopped(_)) {
                    anyhow::bail!("core is already stopped");
                }
                kill_flag.store(true, Ordering::Release);
                let child = {
                    let child = child.lock();
                    child.clone()
                };
                child.kill().await?;
                stated_changed_at.store(get_current_ts(), Ordering::Relaxed);
                Ok(())
            }
            Instance::Service { .. } => {
                Ok(nyanpasu_ipc::client::shortcuts::Client::service_default()
                    .stop_core()
                    .await?)
            }
        }
    }

    #[allow(dead_code)]
    pub async fn restart(&self) -> Result<()> {
        let state = self.state().await;
        if matches!(state.as_ref(), CoreState::Running) {
            self.stop().await?;
        }
        self.start().await
    }

    pub async fn state<'a>(&self) -> Cow<'a, CoreState> {
        match self {
            Instance::Child { child, .. } => {
                let this = child.lock();
                Cow::Borrowed(match this.state() {
                    nyanpasu_utils::core::instance::CoreInstanceState::Running => {
                        &CoreState::Running
                    }
                    nyanpasu_utils::core::instance::CoreInstanceState::Stopped => {
                        &CoreState::Stopped(None)
                    }
                })
            }
            Instance::Service { .. } => {
                let status = nyanpasu_ipc::client::shortcuts::Client::service_default()
                    .status()
                    .await
                    .map(|info| match info.core_infos.state {
                        nyanpasu_ipc::api::status::CoreState::Running => CoreState::Running,
                        nyanpasu_ipc::api::status::CoreState::Stopped(_) => {
                            CoreState::Stopped(None)
                        }
                    })
                    .unwrap_or(CoreState::Stopped(None));
                Cow::Owned(status)
            }
        }
    }

    /// get core state with state changed timestamp
    pub async fn status<'a>(&self) -> (Cow<'a, CoreState>, i64) {
        match self {
            Instance::Child {
                child,
                stated_changed_at,
                ..
            } => {
                let this = child.lock();
                (
                    Cow::Borrowed(match this.state() {
                        nyanpasu_utils::core::instance::CoreInstanceState::Running => {
                            &CoreState::Running
                        }
                        nyanpasu_utils::core::instance::CoreInstanceState::Stopped => {
                            &CoreState::Stopped(None)
                        }
                    }),
                    stated_changed_at.load(Ordering::Relaxed),
                )
            }
            Instance::Service { .. } => {
                let status = nyanpasu_ipc::client::shortcuts::Client::service_default()
                    .status()
                    .await;
                match status {
                    Ok(info) => (
                        Cow::Owned(match info.core_infos.state {
                            nyanpasu_ipc::api::status::CoreState::Running => CoreState::Running,
                            nyanpasu_ipc::api::status::CoreState::Stopped(_) => {
                                CoreState::Stopped(None)
                            }
                        }),
                        info.core_infos.state_changed_at,
                    ),
                    Err(_) => (Cow::Owned(CoreState::Stopped(None)), 0),
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct CoreManager {
    instance: Mutex<Option<Arc<Instance>>>,
    #[cfg(target_os = "macos")]
    previous_dns: tokio::sync::Mutex<Option<Vec<std::net::IpAddr>>>,
}

impl CoreManager {
    pub fn global() -> &'static CoreManager {
        static CORE_MANAGER: OnceCell<CoreManager> = OnceCell::new();
        CORE_MANAGER.get_or_init(|| CoreManager {
            instance: Mutex::new(None),
            #[cfg(target_os = "macos")]
            previous_dns: tokio::sync::Mutex::new(None),
        })
    }

    pub async fn status<'a>(&self) -> (Cow<'a, CoreState>, i64, RunType) {
        let instance = {
            let instance = self.instance.lock();
            instance.as_ref().cloned()
        };
        if let Some(instance) = instance {
            let (state, ts) = instance.status().await;
            (state, ts, instance.run_type())
        } else {
            (
                Cow::Owned(CoreState::Stopped(None)),
                0_i64,
                RunType::default(),
            )
        }
    }

    pub fn init(&self) -> Result<()> {
        tauri::async_runtime::spawn(async {
            // 启动clash
            log_err!(Self::global().run_core().await);
        });

        Ok(())
    }

    /// 检查配置是否正确
    pub async fn check_config(&self) -> Result<()> {
        use nyanpasu_utils::core::instance::CoreInstance;
        let config_path = Config::generate_file(ConfigType::Check)?;
        let config_path = Utf8PathBuf::from_path_buf(config_path)
            .map_err(|_| anyhow::anyhow!("failed to convert config path to utf8 path"))?;

        let clash_core = { Config::verge().latest().clash_core };
        let clash_core = clash_core.unwrap_or(ClashCore::ClashPremium);
        let clash_core: nyanpasu_utils::core::CoreType = (&clash_core).into();

        let app_dir = dirs::app_data_dir()?;
        let app_dir = Utf8PathBuf::from_path_buf(app_dir)
            .map_err(|_| anyhow::anyhow!("failed to convert app dir to utf8 path"))?;
        let binary_path = find_binary_path(&clash_core)?;
        let binary_path = Utf8PathBuf::from_path_buf(binary_path)
            .map_err(|_| anyhow::anyhow!("failed to convert binary path to utf8 path"))?;
        log::debug!(target: "app", "check config in `{clash_core}`");
        CoreInstance::check_config_(&clash_core, &config_path, &binary_path, &app_dir)
            .await
            .context("failed to check config")
            .inspect_err(|e| log::error!(target: "app", "failed to check config: {e:?}"))?;

        Ok(())
    }

    /// 启动核心
    pub async fn run_core(&self) -> Result<()> {
        let run_type = RunType::default();

        {
            let instance = {
                let instance = self.instance.lock();
                instance.as_ref().cloned()
            };
            if let Some(instance) = instance.as_ref()
                && matches!(instance.state().await.as_ref(), CoreState::Running)
            {
                log::debug!(target: "app", "core is already running, stop it first...");
                instance.stop().await?;
            }
        }

        // Reload clash config from file to get latest user preferences (e.g., mode)
        Config::clash().reload();
        log::debug!(target: "app", "reloaded clash config from file");

        if matches!(run_type, RunType::Service) {
            let mut mapping = serde_yaml::Mapping::new();
            mapping.insert(
                "external-controller".into(),
                crate::config::IClashTemp::template()
                    .get_client_info()
                    .server
                    .into(),
            );
            Config::clash().draft().patch_config(mapping);
        }

        // Regenerate runtime config with the reloaded settings
        Config::generate().await?;

        // 检查端口是否可用
        if !matches!(run_type, RunType::Service) {
            Config::clash()
                .latest()
                .prepare_external_controller_port()?;
        } else {
            tracing::info!(
                "service mode active; keep the existing external-controller managed by the service"
            );
        }
        let instance = Arc::new(Instance::try_new(run_type)?);

        #[cfg(target_os = "macos")]
        {
            let enable_tun = Config::verge().latest().enable_tun_mode.unwrap_or(false);
            let _ = self
                .change_default_network_dns(enable_tun)
                .await
                .inspect_err(|e| log::error!(target: "app", "failed to set system dns: {:?}", e));
        }

        {
            let mut this = self.instance.lock();
            *this = Some(instance.clone());
        }
        instance.start().await?;
        wait_for_clash_api_ready(20, Duration::from_millis(250)).await?;
        Config::runtime().apply();
        Handle::refresh_clash();
        Ok(())
    }

    /// 重启内核
    ///
    /// 注意：此函数包含重试逻辑，但有最大重试次数限制以防止无限递归
    pub async fn recover_core(&'static self) -> Result<()> {
        self.recover_core_with_retry(0).await
    }

    /// 带重试计数的内核恢复实现
    async fn recover_core_with_retry(&'static self, retry_count: u32) -> Result<()> {
        const MAX_RETRIES: u32 = 10; // 最多重试 10 次

        if retry_count >= MAX_RETRIES {
            let err = anyhow::anyhow!(
                "Failed to recover clash core after {} attempts, giving up to prevent resource exhaustion",
                MAX_RETRIES
            );
            log::error!(target: "app", "{}", err);
            return Err(err);
        }

        // 清除原来的实例
        {
            let instance = {
                let mut this = self.instance.lock();
                this.take()
            };
            if let Some(instance) = instance
                && matches!(instance.state().await.as_ref(), CoreState::Running)
            {
                log::debug!(target: "app", "core is running, stop it first...");
                instance.stop().await?;
            }
        }

        if let Err(err) = self.run_core().await {
            log::error!(
                target: "app",
                "Failed to recover clash core (attempt {}/{}): {:?}",
                retry_count + 1,
                MAX_RETRIES,
                err
            );

            // 使用指数退避策略：5s, 10s, 20s, ...，最多 60s
            let delay_secs = std::cmp::min(5 * 2u64.pow(retry_count), 60);
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;

            // 在后台线程中重试，因为 recover_core_with_retry 可能不是 Send
            let retry_count = retry_count + 1;
            std::thread::spawn(move || {
                nyanpasu_utils::runtime::block_on(async {
                    let _ = CoreManager::global()
                        .recover_core_with_retry(retry_count)
                        .await;
                })
            });
        } else {
            log::info!(target: "app", "Core recovered successfully after {} attempts", retry_count);
        }

        Ok(())
    }

    /// 停止核心运行
    pub async fn stop_core(&self) -> Result<()> {
        #[cfg(target_os = "macos")]
        let _ = self
            .change_default_network_dns(false)
            .await
            .inspect_err(|e| log::error!(target: "app", "failed to set system dns: {:?}", e));
        let instance = {
            let instance = self.instance.lock();
            instance.as_ref().cloned()
        };
        if let Some(instance) = instance.as_ref() {
            instance.stop().await?;
        }
        Ok(())
    }

    /// 切换核心
    #[instrument(skip(self))]
    pub async fn change_core(&self, clash_core: Option<ClashCore>) -> Result<()> {
        let clash_core = clash_core.ok_or(anyhow::anyhow!("clash core is null"))?;

        log::debug!(target: "app", "change core to `{clash_core}`");

        Config::verge().draft().clash_core = Some(clash_core);

        // 更新配置
        Config::generate().await?;

        self.check_config().await?;

        // 清掉旧日志
        Logger::global().clear_log();

        match self.run_core().await {
            Ok(_) => {
                tracing::info!("change core success");
                Config::verge().apply();
                Config::runtime().apply();
                log_err!(Config::verge().latest().save_file());
                Ok(())
            }
            Err(err) => {
                tracing::error!("failed to change core: {err:?}");
                Config::verge().discard();
                Config::runtime().discard();
                self.run_core().await?;
                Err(err)
            }
        }
    }

    /// 更新proxies那些
    /// 如果涉及端口和外部控制则需要重启
    pub async fn update_config(&self) -> Result<()> {
        log::debug!(target: "app", "try to update clash config");

        // 更新配置
        Config::generate().await?;

        // 检查配置是否正常
        self.check_config().await?;

        self.load_generated_config().await
    }

    /// Load the already generated and checked configuration without running
    /// profile scripts a second time. Commit runtime state only after acceptance.
    pub async fn load_generated_config(&self) -> Result<()> {
        // 更新运行时配置
        let path = Config::generate_file(ConfigType::Run)?;
        let path = dirs::path_to_str(&path)?;

        let managed = {
            let instance = self.instance.lock();
            matches!(
                instance.as_ref().map(|instance| instance.run_type()),
                Some(RunType::Service)
            )
        };
        if managed {
            let core = Config::verge().latest().clash_core.unwrap_or_default();
            let config = tokio::fs::read_to_string(path).await?;
            crate::core::service::config::reconcile(&(&core).into(), config).await?;
            Config::runtime().apply();
            return Ok(());
        }

        // 发送请求 发送5次
        for i in 0..5 {
            match api::put_configs(path).await {
                Ok(_) => break,
                Err(err) => {
                    if i < 4 {
                        log::info!(target: "app", "{err:?}");
                    } else {
                        bail!(err);
                    }
                }
            }
            sleep(Duration::from_millis(250)).await;
        }

        Config::runtime().apply();
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub async fn change_default_network_dns(&self, enabled: bool) -> Result<()> {
        use anyhow::Context;
        use nyanpasu_utils::network::macos::*;

        let run_type = RunType::default();

        log::debug!(target: "app", "try to set system dns");
        let default_device =
            get_default_network_hardware_port().context("failed to get default network device")?;
        log::debug!(target: "app", "current default network device: {:?}", default_device);
        let tun_device_ip = Config::clash()
            .clone()
            .latest()
            .get_tun_device_ip()
            .parse::<std::net::IpAddr>()
            .context("failed to parse tun device ip")?;
        log::debug!(target: "app", "current tun device ip: {:?}", tun_device_ip);

        let current_dns = get_dns(&default_device).context("failed to get current dns")?;
        log::debug!(target: "app", "current dns: {:?}", current_dns);
        let current_dns_contains_tun_device_ip = current_dns
            .as_ref()
            .is_some_and(|dns| dns.contains(&tun_device_ip));
        let mut previous_dns = self.previous_dns.lock().await;
        let previous_dns_clone = previous_dns.clone();
        let new_dns = match enabled {
            true if !current_dns_contains_tun_device_ip => {
                *previous_dns = current_dns;
                Some(Some(vec![tun_device_ip]))
            }
            false if current_dns_contains_tun_device_ip => Some(previous_dns.take()),
            _ => None,
        };
        if let Some(new_dns) = new_dns {
            log::debug!(target: "app", "set new dns: {:?}", new_dns);
            let result = match run_type {
                RunType::Service => {
                    nyanpasu_ipc::client::shortcuts::Client::service_default()
                        .set_dns(&NetworkSetDnsReq {
                            // FIXME: improve this type notation
                            dns_servers: new_dns
                                .as_ref()
                                .map(|dns| dns.iter().map(Cow::Borrowed).collect()),
                        })
                        .await
                        .map_err(anyhow::Error::from)
                }
                _ => set_dns(&default_device, new_dns).map_err(anyhow::Error::from),
            };
            if let Err(e) = result.context("failed to set system dns") {
                *previous_dns = previous_dns_clone;
                return Err(e);
            }
        }
        Ok(())
    }
}

// TODO: support system path search via a config or flag
// FIXME: move this fn to nyanpasu-utils
/// Search the binary path of the core: Data Dir -> Sidecar Dir
pub fn find_binary_path(core_type: &nyanpasu_utils::core::CoreType) -> std::io::Result<PathBuf> {
    let data_dir = dirs::app_data_dir()
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::NotFound, err.to_string()))?;
    let binary_path = data_dir.join(core_type.get_executable_name());
    if binary_path.exists() {
        return Ok(binary_path);
    }
    let app_dir = dirs::app_install_dir()
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::NotFound, err.to_string()))?;
    let binary_path = app_dir.join(core_type.get_executable_name());
    if binary_path.exists() {
        return Ok(binary_path);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("{} not found", core_type.get_executable_name()),
    ))
}
