//! heatpunkOS firmware backend for asic-rs.
//!
//! heatpunkOS (the firmware on the Mujina/Antminer S9) exposes a REST API
//! under `/api/v0/...` and an HTML console whose title is `heatpunkOS`.
//! It does not serve Braiins' GraphQL endpoint, even though the console
//! contains the phrase "Braiins OS" in a tuner-help sentence. This backend
//! identifies the firmware from the `heatpunkOS` title and builds a miner
//! that talks to `/api/v0`.

use std::{
    collections::HashMap,
    fmt::{Display, Formatter},
    net::IpAddr,
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, bail};
use asic_rs_core::{
    config::{
        collector::{ConfigCollector, ConfigExtractor, ConfigField, ConfigLocation},
        fan::FanConfig,
        pools::PoolGroupConfig,
        tuning::TuningConfig,
    },
    data::{
        board::BoardData,
        collector::{
            DataCollector, DataExtractor, DataField, DataLocation, get_by_pointer,
        },
        command::{DiscoveryCommand, MinerCommand},
        device::{DeviceInfo, HashAlgorithm, MinerHardware},
        fan::FanData,
        firmware::{FirmwareImage, FirmwareStats},
        hashrate::{HashRate, HashRateUnit},
        message::{MessageSeverity, MinerMessage},
        miner::TuningTarget,
        operating_state::OperatingState,
        pool::{PoolData, PoolGroupData, PoolURL},
    },
    discovery::HTTP_WEB_ROOT,
    errors::ModelSelectionError,
    traits::{
        discovery::DiscoveryCommands,
        entry::FirmwareEntry,
        firmware::MinerFirmware,
        identification::{FirmwareIdentification, WebResponse},
        miner::*,
        model::{MinerModel, MinerModelAlgorithm},
    },
    util::unix_timestamp_secs,
};
use async_trait::async_trait;
use macaddr::MacAddr;
use measurements::{AngularVelocity, Frequency, Power, Temperature, Voltage};
use reqwest::{Client, Method};
use semver::Version;
use serde_json::{Value, json};

const HEATPUNK_WEB_PORT: u16 = 80;
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Firmware name reported in `DeviceInfo.firmware` and the registry.
pub const FIRMWARE_NAME: &str = "heatpunkOS";

// REST commands used by the data and config collectors.
const CMD_MINER: MinerCommand = MinerCommand::WebAPI {
    command: "miner",
    parameters: None,
};
const CMD_VERSION: MinerCommand = MinerCommand::WebAPI {
    command: "version",
    parameters: None,
};
const CMD_SYSTEM: MinerCommand = MinerCommand::WebAPI {
    command: "system",
    parameters: None,
};
const CMD_POWER: MinerCommand = MinerCommand::WebAPI {
    command: "power",
    parameters: None,
};
const CMD_POOL: MinerCommand = MinerCommand::WebAPI {
    command: "pool",
    parameters: None,
};
const CMD_FAN: MinerCommand = MinerCommand::WebAPI {
    command: "fan",
    parameters: None,
};

/// Build the default asic-rs firmware registry with heatpunkOS inserted first.
///
/// Order matters: heatpunkOS' HTML contains the phrase "Braiins OS" in a
/// tuner-help sentence, so it must be checked before Braiins' identify_web.
pub fn heatpunk_registry() -> Vec<std::sync::Arc<dyn FirmwareEntry>> {
    let mut registry = asic_rs::factory::default_firmware_registry();
    registry.insert(0, std::sync::Arc::new(HeatpunkOsFirmware));
    registry
}

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

/// Model reported by a heatpunkOS miner.
///
/// heatpunkOS runs on hardware of other makes (the live unit is an Antminer
/// S9), so the model carries the hardware's model name and hardware shape
/// discovered from `/api/v0/miner`.
#[derive(Debug, Clone, PartialEq)]
pub struct HeatpunkModel {
    pub name: String,
    pub hardware: MinerHardware,
}

impl HeatpunkModel {
    pub fn new(name: impl Into<String>, hardware: MinerHardware) -> Self {
        Self {
            name: name.into(),
            hardware,
        }
    }

    /// Build a model from the `/api/v0/miner` telemetry snapshot.
    pub fn from_miner_json(value: &Value) -> Self {
        let boards = value.get("boards").and_then(Value::as_array);
        let first = boards.and_then(|b| b.first());

        let raw_name = first
            .and_then(|b| b.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Mujina");

        // The UI shows "{make} {model}", with make = "Heatpunk". Avoid
        // repeating the vendor prefix in the display name ("Heatpunk S9"
        // rather than "Heatpunk Antminer S9").
        let name = strip_model_prefix(raw_name);

        // A heatpunkOS `boards[]` entry can carry multiple hashboard threads
        // (the S9 reports one "s9" board with J6/J7/J8 threads). Count the
        // threads as expected hashboards, falling back to board entries.
        let thread_count: usize = boards
            .map(|b| {
                b.iter()
                    .map(|board| {
                        board
                            .get("threads")
                            .and_then(Value::as_array)
                            .map(|t| t.len())
                            .unwrap_or(0)
                    })
                    .sum()
            })
            .unwrap_or(0);
        let board_count = if thread_count > 0 {
            thread_count
        } else {
            boards
                .map(|b| b.len())
                .filter(|n| *n > 0)
                .unwrap_or(1)
        };
        let chips_per_board = first
            .and_then(|b| b.pointer("/power_estimate/chips"))
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| *n > 0)
            .unwrap_or(63);
        let fan_count = first
            .and_then(|b| b.get("fans"))
            .and_then(Value::as_array)
            .map(|fans| fans.len() as u8)
            .filter(|n| *n > 0)
            .unwrap_or(2);

        let hardware = MinerHardware {
            fans: Some(fan_count),
            boards: Some(vec![Some(chips_per_board); board_count]),
        };
        Self { name, hardware }
    }
}

fn strip_model_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("antminer ") {
        let rest = trimmed[trimmed.len() - rest.len()..].trim();
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    trimmed.to_string()
}

impl Display for HeatpunkModel {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl From<HeatpunkModel> for MinerHardware {
    fn from(model: HeatpunkModel) -> Self {
        model.hardware
    }
}

impl MinerModelAlgorithm for HeatpunkModel {
    fn hash_algorithm(&self) -> HashAlgorithm {
        HashAlgorithm::SHA256
    }
}

impl MinerModel for HeatpunkModel {
    fn make_name(&self) -> String {
        "Heatpunk".to_string()
    }

    fn is_known(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Firmware entry
// ---------------------------------------------------------------------------

#[derive(Default, Debug, Clone)]
pub struct HeatpunkOsFirmware;

impl Display for HeatpunkOsFirmware {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{FIRMWARE_NAME}")
    }
}

impl DiscoveryCommands for HeatpunkOsFirmware {
    fn get_discovery_commands(&self) -> Vec<DiscoveryCommand> {
        vec![HTTP_WEB_ROOT]
    }
}

impl FirmwareIdentification for HeatpunkOsFirmware {
    fn identify_web(&self, response: &WebResponse<'_>) -> bool {
        // The heatpunkOS console title is exactly "<title>heatpunkOS</title>".
        // Do NOT match "Braiins OS": heatpunkOS' tuner help text mentions it.
        response.body.contains("heatpunkOS")
    }

    fn is_stock(&self) -> bool {
        false
    }
}

async fn get_model_with_auth(
    ip: IpAddr,
    auth: Option<&MinerAuth>,
) -> Result<HeatpunkModel, ModelSelectionError> {
    let web = match auth {
        Some(auth) => HeatpunkWebAPI::with_auth(ip, auth.clone()),
        None => HeatpunkWebAPI::new(ip),
    };
    let miner_json = web
        .get_miner()
        .await
        .map_err(|_| ModelSelectionError::NoModelResponse)?;
    if !miner_json.is_object() {
        return Err(ModelSelectionError::UnexpectedModelResponse);
    }
    Ok(HeatpunkModel::from_miner_json(&miner_json))
}

async fn get_version_with_auth(
    ip: IpAddr,
    auth: Option<&MinerAuth>,
) -> Option<Version> {
    let web = match auth {
        Some(auth) => HeatpunkWebAPI::with_auth(ip, auth.clone()),
        None => HeatpunkWebAPI::new(ip),
    };
    parse_version(&web.get_version().await.ok()?)
}

fn parse_version(value: &Value) -> Option<Version> {
    let raw = value
        .get("version")
        .and_then(Value::as_str)?
        .trim()
        .trim_start_matches('v');
    let mut normalized = raw.to_string();
    // Accept "0.1" / "1" in addition to full semver.
    while normalized.matches('.').count() < 2 {
        normalized.push_str(".0");
    }
    Version::parse(&normalized).ok()
}

#[async_trait]
impl MinerFirmware for HeatpunkOsFirmware {
    type Model = HeatpunkModel;

    async fn get_model(ip: IpAddr) -> Result<Self::Model, ModelSelectionError> {
        get_model_with_auth(ip, None).await
    }

    async fn get_version(ip: IpAddr) -> Option<Version> {
        get_version_with_auth(ip, None).await
    }
}

#[async_trait]
impl FirmwareEntry for HeatpunkOsFirmware {
    async fn build_miner(
        &self,
        ip: IpAddr,
        auth: Option<&MinerAuth>,
    ) -> Result<Box<dyn Miner>, ModelSelectionError> {
        let model = get_model_with_auth(ip, auth).await?;
        let version = get_version_with_auth(ip, auth).await;
        let mut miner = HeatpunkMiner::new(ip, model, version);
        if let Some(auth) = auth {
            miner.set_auth(auth.clone());
        }
        Ok(Box::new(miner))
    }
}

// ---------------------------------------------------------------------------
// HTTP client for /api/v0
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HeatpunkWebAPI {
    ip: IpAddr,
    port: u16,
    auth: MinerAuth,
}

#[allow(dead_code)]
impl HeatpunkWebAPI {
    pub fn new(ip: IpAddr) -> Self {
        Self {
            ip,
            port: HEATPUNK_WEB_PORT,
            auth: MinerAuth::new("", ""),
        }
    }

    pub fn with_auth(ip: IpAddr, auth: MinerAuth) -> Self {
        Self {
            ip,
            port: HEATPUNK_WEB_PORT,
            auth,
        }
    }

    #[cfg(test)]
    pub fn new_with_port(ip: IpAddr, port: u16) -> Self {
        Self {
            ip,
            port,
            auth: MinerAuth::new("", ""),
        }
    }

    pub fn set_auth(&mut self, auth: MinerAuth) {
        self.auth = auth;
    }

    fn client() -> anyhow::Result<Client> {
        Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .context("failed to build heatpunkOS HTTP client")
    }

    /// Send a request to `/api/v0/{command}`.
    #[allow(dead_code)]
    pub async fn send_command(
        &self,
        command: &str,
        parameters: Option<Value>,
        method: Method,
    ) -> anyhow::Result<Value> {
        let url = format!(
            "http://{}:{}/api/v0/{}",
            self.ip, self.port, command
        );
        let client = Self::client()?;
        let mut builder = match method {
            Method::GET => client.get(&url),
            Method::POST => client.post(&url),
            Method::PATCH => client.patch(&url),
            Method::PUT => client.put(&url),
            Method::DELETE => client.delete(&url),
            _ => bail!("unsupported HTTP method for heatpunkOS: {method}"),
        };

        // heatpunkOS auth is optional HTTP Basic. Only attach credentials
        // when a password is configured; discovery/empty auth sends none.
        let password = self.auth.password();
        if !password.is_empty() {
            builder = builder.basic_auth(self.auth.username(), Some(password));
        }
        if let Some(body) = parameters
            && method != Method::GET
            && method != Method::DELETE
        {
            builder = builder.json(&body);
        }

        let response = builder
            .send()
            .await
            .with_context(|| format!("heatpunkOS request failed: {method} {url}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .with_context(|| format!("heatpunkOS response read failed: {method} {url}"))?;

        if !status.is_success() {
            let body = text.trim();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                bail!(
                    "heatpunkOS unauthorized (HTTP {}): {}",
                    status.as_u16(),
                    body
                );
            }
            bail!(
                "heatpunkOS HTTP {} for {} {}: {}",
                status.as_u16(),
                method,
                url,
                body
            );
        }

        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    pub async fn get_miner(&self) -> anyhow::Result<Value> {
        self.send_command("miner", None, Method::GET).await
    }

    pub async fn get_version(&self) -> anyhow::Result<Value> {
        self.send_command("version", None, Method::GET).await
    }

    pub async fn get_system(&self) -> anyhow::Result<Value> {
        self.send_command("system", None, Method::GET).await
    }

    pub async fn get_power(&self) -> anyhow::Result<Value> {
        self.send_command("power", None, Method::GET).await
    }

    pub async fn get_pool(&self) -> anyhow::Result<Value> {
        self.send_command("pool", None, Method::GET).await
    }

    pub async fn get_fan(&self) -> anyhow::Result<Value> {
        self.send_command("fan", None, Method::GET).await
    }

    pub async fn set_paused(&self, paused: bool) -> anyhow::Result<Value> {
        self.send_command(
            "miner",
            Some(json!({ "paused": paused })),
            Method::PATCH,
        )
        .await
    }

    pub async fn set_power_target(&self, watts: f64) -> anyhow::Result<Value> {
        let watts = if watts.is_finite() && watts > 0.0 {
            watts.round() as u64
        } else {
            bail!("power target must be a positive number");
        };
        self.send_command(
            "power",
            Some(json!({ "target_watts": watts, "reboot": false })),
            Method::PATCH,
        )
        .await
    }

    pub async fn patch_fan(&self, body: Value) -> anyhow::Result<Value> {
        self.send_command("fan", Some(body), Method::PATCH).await
    }

    pub async fn patch_pool(&self, body: Value) -> anyhow::Result<Value> {
        self.send_command("pool", Some(body), Method::PATCH).await
    }

    pub async fn reboot(&self) -> anyhow::Result<Value> {
        self.send_command(
            "actions/reboot",
            Some(json!({ "confirm": true })),
            Method::POST,
        )
        .await
    }

    pub async fn identify(&self, duration_secs: u64) -> anyhow::Result<Value> {
        let secs = duration_secs.clamp(1, 60);
        self.send_command(
            "actions/identify",
            Some(json!({ "duration_secs": secs })),
            Method::POST,
        )
        .await
    }

    pub async fn get_logs(&self, count: usize) -> anyhow::Result<Value> {
        self.send_command(&format!("logs?count={count}"), None, Method::GET)
            .await
    }
}

#[async_trait]
impl APIClient for HeatpunkWebAPI {
    async fn get_api_result(&self, command: &MinerCommand) -> anyhow::Result<Value> {
        match command {
            MinerCommand::WebAPI {
                command,
                parameters,
            } => {
                self.send_command(command, parameters.clone(), Method::GET)
                    .await
            }
            _ => bail!("Unsupported command type for {FIRMWARE_NAME} API"),
        }
    }
}

// ---------------------------------------------------------------------------
// Miner
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct HeatpunkMiner {
    ip: IpAddr,
    web: HeatpunkWebAPI,
    device_info: DeviceInfo,
}

impl HeatpunkMiner {
    pub fn new(ip: IpAddr, model: HeatpunkModel, _version: Option<Version>) -> Self {
        Self {
            ip,
            web: HeatpunkWebAPI::new(ip),
            device_info: DeviceInfo::new(model, HeatpunkOsFirmware, HashAlgorithm::SHA256),
        }
    }

    #[cfg(test)]
    fn with_port(ip: IpAddr, model: HeatpunkModel, port: u16) -> Self {
        Self {
            ip,
            web: HeatpunkWebAPI::new_with_port(ip, port),
            device_info: DeviceInfo::new(model, HeatpunkOsFirmware, HashAlgorithm::SHA256),
        }
    }

    /// Trigger the firmware's LED identify pattern (`POST /api/v0/actions/identify`).
    pub async fn identify(&self, duration_secs: u64) -> anyhow::Result<bool> {
        self.web.identify(duration_secs).await?;
        Ok(true)
    }

    fn miner_root<'a>(data: &'a HashMap<DataField, Value>, field: DataField) -> Option<&'a Value> {
        data.get(&field)
    }
}

fn as_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_u64().map(|n| n as f64))
            .or_else(|| value.as_i64().map(|n| n as f64))
    })
}

fn as_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64))
    })
}

fn as_bool(v: Option<&Value>) -> Option<bool> {
    v.and_then(Value::as_bool)
}

fn board_chip_temp(board: &Value) -> Option<f64> {
    board
        .get("temperatures")
        .and_then(Value::as_array)
        .map(|temps| {
            temps
                .iter()
                .filter_map(|t| as_f64(t.get("temperature_c")))
                .fold(None::<f64>, |acc, t| Some(acc.map_or(t, |a| a.max(t))))
        })
        .flatten()
}

fn board_working_chips(board: &Value) -> Option<u16> {
    board
        .pointer("/power_estimate/chips")
        .and_then(Value::as_u64)
        .or_else(|| {
            board
                .get("threads")
                .and_then(Value::as_array)
                .map(|threads| {
                    threads
                        .iter()
                        .filter(|t| t.get("is_active").and_then(Value::as_bool) == Some(true))
                        .count() as u64
                })
        })
        .and_then(|n| u16::try_from(n).ok())
}

fn board_is_active(board: &Value) -> bool {
    board
        .get("threads")
        .and_then(Value::as_array)
        .is_some_and(|threads| {
            threads.iter().any(|t| {
                t.get("is_active").and_then(Value::as_bool) == Some(true)
                    || t.get("is_detected").and_then(Value::as_bool) == Some(true)
            })
        })
}

fn board_hashrate(board: &Value, algo: HashAlgorithm) -> Option<HashRate> {
    let total: u64 = board
        .get("threads")
        .and_then(Value::as_array)
        .map(|threads| {
            threads
                .iter()
                .filter_map(|t| as_u64(t.get("hashrate")))
                .sum()
        })
        .unwrap_or(0);
    Some(
        HashRate {
            value: total as f64,
            unit: HashRateUnit::Hash,
            algo,
        }
        .as_default_unit(),
    )
}

fn fan_list(boards: &[Value]) -> Vec<FanData> {
    let mut fans = Vec::new();
    for board in boards {
        if let Some(arr) = board.get("fans").and_then(Value::as_array) {
            for fan in arr {
                let position = fans.len() as i16;
                let rpm = as_f64(fan.get("rpm")).filter(|r| *r >= 0.0).map(AngularVelocity::from_rpm);
                fans.push(FanData { position, rpm });
            }
        }
    }
    fans
}

#[async_trait]
impl GetMAC for HeatpunkMiner {
    fn parse_mac(&self, data: &HashMap<DataField, Value>) -> Option<MacAddr> {
        let raw = Self::miner_root(data, DataField::Mac)?
            .get("mac")?
            .as_str()?;
        MacAddr::from_str(raw).ok()
    }
}

#[async_trait]
impl GetSerialNumber for HeatpunkMiner {
    // heatpunkOS /api/v0/miner does not expose a control-board serial yet.
}

#[async_trait]
impl GetHostname for HeatpunkMiner {
    fn parse_hostname(&self, data: &HashMap<DataField, Value>) -> Option<String> {
        Self::miner_root(data, DataField::Hostname)?
            .get("hostname")?
            .as_str()
            .map(str::to_string)
    }
}

#[async_trait]
impl GetApiVersion for HeatpunkMiner {
    fn parse_api_version(&self, _data: &HashMap<DataField, Value>) -> Option<String> {
        Some("v0".to_string())
    }
}

#[async_trait]
impl GetFirmwareVersion for HeatpunkMiner {
    fn parse_firmware_version(&self, data: &HashMap<DataField, Value>) -> Option<String> {
        Self::miner_root(data, DataField::FirmwareVersion)?
            .get("version")?
            .as_str()
            .map(str::to_string)
    }
}

#[async_trait]
impl GetControlBoardVersion for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetHashboards for HeatpunkMiner {
    fn parse_hashboards(&self, data: &HashMap<DataField, Value>) -> Vec<BoardData> {
        let algo = self.device_info.algo;
        let Some(root) = Self::miner_root(data, DataField::Hashboards) else {
            return Vec::new();
        };
        let Some(boards) = root.get("boards").and_then(Value::as_array) else {
            return Vec::new();
        };

        let mut result: Vec<BoardData> = Vec::new();
        for board in boards {
            let threads = board.get("threads").and_then(Value::as_array);
            match threads {
                Some(threads) if !threads.is_empty() => {
                    for thread in threads {
                        let idx = result.len();
                        let position = idx as u8;
                        let mut out = BoardData::new(
                            position,
                            self.device_info.hardware.chips_for_board(idx),
                        );
                        let active = thread
                            .get("is_active")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || thread
                                .get("is_detected")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                        out.active = Some(active);
                        if active {
                            out.outlet_chip_temperature =
                                board_chip_temp(board).map(Temperature::from_celsius);
                            out.working_chips = board_working_chips(board);
                            out.voltage = as_f64(board.pointer("/thermal/voltage_target_v"))
                                .map(Voltage::from_volts);
                            out.frequency = as_f64(board.pointer("/power_estimate/pll_mhz"))
                                .map(Frequency::from_megahertz);
                        } else {
                            out.working_chips = Some(0);
                        }
                        out.hashrate = Some(
                            HashRate {
                                value: as_u64(thread.get("hashrate")).unwrap_or(0) as f64,
                                unit: HashRateUnit::Hash,
                                algo,
                            }
                            .as_default_unit(),
                        );
                        result.push(out);
                    }
                }
                _ => {
                    let idx = result.len();
                    let position = idx as u8;
                    let mut out = BoardData::new(
                        position,
                        self.device_info.hardware.chips_for_board(idx),
                    );
                    out.outlet_chip_temperature =
                        board_chip_temp(board).map(Temperature::from_celsius);
                    out.working_chips = board_working_chips(board);
                    out.hashrate = board_hashrate(board, algo);
                    out.active = Some(board_is_active(board));
                    out.serial_number = board
                        .get("serial")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    out.voltage = as_f64(board.pointer("/thermal/voltage_target_v"))
                        .map(Voltage::from_volts);
                    out.frequency = as_f64(board.pointer("/power_estimate/pll_mhz"))
                        .map(Frequency::from_megahertz);
                    result.push(out);
                }
            }
        }
        result
    }
}

#[async_trait]
impl GetHashrate for HeatpunkMiner {
    fn parse_hashrate(&self, data: &HashMap<DataField, Value>) -> Option<HashRate> {
        let root = Self::miner_root(data, DataField::Hashrate)?;
        let value = as_f64(root.get("hashrate"))?;
        Some(
            HashRate {
                value,
                unit: HashRateUnit::Hash,
                algo: self.device_info.algo,
            }
            .as_default_unit(),
        )
    }
}

#[async_trait]
impl GetExpectedHashrate for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetFans for HeatpunkMiner {
    fn parse_fans(&self, data: &HashMap<DataField, Value>) -> Vec<FanData> {
        let Some(root) = Self::miner_root(data, DataField::Fans) else {
            return Vec::new();
        };
        let boards: Vec<Value> = root
            .get("boards")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        fan_list(&boards)
    }
}

#[async_trait]
impl GetPsuFans for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetPsus for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetFluidTemperature for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetWattage for HeatpunkMiner {
    fn parse_wattage(&self, data: &HashMap<DataField, Value>) -> Option<Power> {
        let root = Self::miner_root(data, DataField::Wattage)?;
        let boards = root.get("boards")?.as_array()?;

        // Prefer real power measurements when a board reports them; the S9
        // has none, so fall back to the firmware's model-based estimate.
        let measured: f64 = boards
            .iter()
            .flat_map(|board| {
                board
                    .get("powers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|p| as_f64(p.get("power_w")))
            .sum();
        if measured > 0.0 {
            return Some(Power::from_watts(measured));
        }

        let estimated: f64 = boards
            .iter()
            .filter_map(|board| as_f64(board.pointer("/power_estimate/power_w")))
            .sum();
        if estimated > 0.0 {
            Some(Power::from_watts(estimated))
        } else {
            None
        }
    }
}

#[async_trait]
impl GetTuningPercent for HeatpunkMiner {
    fn parse_tuning_percent(&self, data: &HashMap<DataField, Value>) -> Option<u8> {
        let root = Self::miner_root(data, DataField::TuningPercent)?;
        as_u64(root.get("power_target_pct")).and_then(|n| u8::try_from(n).ok())
    }
}

#[async_trait]
impl GetTuningTarget for HeatpunkMiner {
    fn parse_tuning_target(&self, data: &HashMap<DataField, Value>) -> Option<TuningTarget> {
        let root = Self::miner_root(data, DataField::TuningTarget)?;
        as_f64(root.get("target_watts"))
            .filter(|w| *w > 0.0)
            .map(|w| TuningTarget::Power(Power::from_watts(w)))
    }
}

#[async_trait]
impl GetScaledTuningTarget for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetTuningCapabilities for HeatpunkMiner {
    // heatpunkOS exposes a saved target but no factory min/max envelope.
}

#[async_trait]
impl GetLightFlashing for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetMessages for HeatpunkMiner {
    fn parse_messages(&self, data: &HashMap<DataField, Value>) -> Vec<MinerMessage> {
        let Some(root) = Self::miner_root(data, DataField::Messages) else {
            return Vec::new();
        };
        let timestamp = unix_timestamp_secs() as u32;
        let mut messages = Vec::new();
        if let Some(reason) = root.get("last_reject_reason").and_then(Value::as_str)
            && !reason.trim().is_empty()
        {
            messages.push(MinerMessage::new(
                timestamp,
                0,
                reason.to_string(),
                MessageSeverity::Warning,
            ));
        }
        if let Some(pool_message) = root.get("pool_message").and_then(Value::as_str)
            && !pool_message.trim().is_empty()
        {
            messages.push(MinerMessage::new(
                timestamp,
                0,
                pool_message.to_string(),
                MessageSeverity::Info,
            ));
        }
        messages
    }
}

#[async_trait]
impl GetUptime for HeatpunkMiner {
    fn parse_uptime(&self, data: &HashMap<DataField, Value>) -> Option<Duration> {
        let root = Self::miner_root(data, DataField::Uptime)?;
        as_u64(root.get("uptime_secs")).map(Duration::from_secs)
    }
}

#[async_trait]
impl GetIsMining for HeatpunkMiner {
    fn parse_is_mining(&self, data: &HashMap<DataField, Value>) -> bool {
        let Some(root) = Self::miner_root(data, DataField::IsMining) else {
            return true;
        };
        !as_bool(root.get("paused")).unwrap_or(false)
    }
}

#[async_trait]
impl GetOperatingState for HeatpunkMiner {
    fn parse_operating_state(&self, data: &HashMap<DataField, Value>) -> Option<OperatingState> {
        let root = Self::miner_root(data, DataField::OperatingState)?;
        let paused = as_bool(root.get("paused"))?;
        Some(if paused {
            OperatingState::Paused {}
        } else {
            OperatingState::Mining {}
        })
    }
}

#[async_trait]
impl GetDevFeeConnected for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetPools for HeatpunkMiner {
    fn parse_pools(&self, data: &HashMap<DataField, Value>) -> Vec<PoolGroupData> {
        let Some(root) = Self::miner_root(data, DataField::Pools) else {
            return Vec::new();
        };
        let user = root
            .pointer("/config/user_worker")
            .and_then(Value::as_str)
            .map(str::to_string);

        let runtime_pools = root
            .pointer("/runtime/pools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut pools: Vec<PoolData> = Vec::new();
        if !runtime_pools.is_empty() {
            for (idx, pool) in runtime_pools.iter().enumerate() {
                let url = pool
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty())
                    .map(|u| PoolURL::from(u.to_string()));
                let active = as_bool(pool.get("active"));
                let alive = as_bool(pool.get("up"));
                pools.push(PoolData {
                    position: Some(idx as u16),
                    url,
                    accepted_shares: None,
                    rejected_shares: None,
                    last_share_time: None,
                    active,
                    alive,
                    user: user.clone(),
                });
            }
        } else {
            for (idx, key) in ["primary", "secondary", "fallback"].iter().enumerate() {
                let url = root
                    .pointer(&format!("/config/{key}"))
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty())
                    .map(|u| PoolURL::from(u.to_string()));
                if url.is_some() {
                    pools.push(PoolData {
                        position: Some(idx as u16),
                        url,
                        accepted_shares: None,
                        rejected_shares: None,
                        last_share_time: None,
                        active: None,
                        alive: None,
                        user: user.clone(),
                    });
                }
            }
        }

        if pools.is_empty() {
            return Vec::new();
        }
        vec![PoolGroupData {
            name: String::new(),
            quota: 1,
            pools,
        }]
    }
}

#[async_trait]
impl GetBestShare for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetSessionBestShare for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl GetConfigsLocations for HeatpunkMiner {
    fn get_configs_locations(&self, config_field: ConfigField) -> Vec<ConfigLocation> {
        let command = match config_field {
            ConfigField::Tuning => CMD_POWER,
            ConfigField::Fan => CMD_FAN,
            _ => return Vec::new(),
        };
        vec![(
            command,
            ConfigExtractor {
                func: get_by_pointer,
                key: Some(""),
                tag: None,
            },
        )]
    }
}

impl CollectConfigs for HeatpunkMiner {
    fn get_config_collector(&self) -> ConfigCollector<'_> {
        ConfigCollector::new(self)
    }
}

#[async_trait]
impl GetDataLocations for HeatpunkMiner {
    fn get_locations(&self, data_field: DataField) -> Vec<DataLocation> {
        let command = match data_field {
            DataField::FirmwareVersion | DataField::ApiVersion => CMD_VERSION,
            DataField::Mac | DataField::Hostname => CMD_SYSTEM,
            DataField::TuningPercent
            | DataField::TuningTarget
            | DataField::TuningCapabilities => CMD_POWER,
            DataField::Pools => CMD_POOL,
            DataField::Hashboards
            | DataField::Chips
            | DataField::Hashrate
            | DataField::Fans
            | DataField::Wattage
            | DataField::Uptime
            | DataField::IsMining
            | DataField::OperatingState
            | DataField::Messages => CMD_MINER,
            _ => return Vec::new(),
        };
        vec![(
            command,
            DataExtractor {
                func: get_by_pointer,
                key: Some(""),
                tag: None,
            },
        )]
    }
}

impl CollectData for HeatpunkMiner {
    fn get_collector(&self) -> DataCollector<'_> {
        DataCollector::new(self)
    }
}

impl GetIP for HeatpunkMiner {
    fn get_ip(&self) -> IpAddr {
        self.ip
    }
}

impl GetDeviceInfo for HeatpunkMiner {
    fn get_device_info(&self) -> DeviceInfo {
        self.device_info.clone()
    }
}

#[async_trait]
impl APIClient for HeatpunkMiner {
    async fn get_api_result(&self, command: &MinerCommand) -> anyhow::Result<Value> {
        self.web.get_api_result(command).await
    }
}

// ---------------------------------------------------------------------------
// Control operations
// ---------------------------------------------------------------------------

#[async_trait]
impl SetFaultLight for HeatpunkMiner {
    async fn set_fault_light(&self, fault: bool) -> anyhow::Result<bool> {
        if fault {
            self.identify(10).await
        } else {
            bail!("heatpunkOS cannot cancel an active identify blink")
        }
    }

    fn supports_set_fault_light(&self) -> bool {
        true
    }
}

#[async_trait]
impl SetPowerLimit for HeatpunkMiner {
    fn supports_set_power_limit(&self) -> bool {
        false
    }
}

#[async_trait]
impl SetHashboardsEnabled for HeatpunkMiner {
    // Not supported by heatpunkOS.
}

#[async_trait]
impl SetTuningPercent for HeatpunkMiner {
    // Not supported by heatpunkOS.
}

#[async_trait]
impl SupportsPresets for HeatpunkMiner {
    // heatpunkOS has no named presets.
}

#[async_trait]
impl Restart for HeatpunkMiner {
    async fn restart(&self) -> anyhow::Result<bool> {
        self.web.reboot().await?;
        Ok(true)
    }

    fn supports_restart(&self) -> bool {
        true
    }
}

#[async_trait]
impl RestartMining for HeatpunkMiner {
    // heatpunkOS has no restart-mining-without-reboot action.
}

#[async_trait]
impl Pause for HeatpunkMiner {
    async fn pause(&self, _at_time: Option<Duration>) -> anyhow::Result<bool> {
        self.web.set_paused(true).await?;
        Ok(true)
    }

    fn supports_pause(&self) -> bool {
        true
    }
}

#[async_trait]
impl Resume for HeatpunkMiner {
    async fn resume(&self, _at_time: Option<Duration>) -> anyhow::Result<bool> {
        self.web.set_paused(false).await?;
        Ok(true)
    }

    fn supports_resume(&self) -> bool {
        true
    }
}

#[async_trait]
impl ChangePassword for HeatpunkMiner {
    fn supports_change_password(&self) -> bool {
        false
    }
}

#[async_trait]
impl FactoryReset for HeatpunkMiner {
    fn supports_factory_reset(&self) -> bool {
        false
    }
}

#[async_trait]
impl ReadLogs for HeatpunkMiner {
    async fn read_logs(&self) -> anyhow::Result<String> {
        let response = self.web.get_logs(500).await?;
        let entries = response
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = String::new();
        for entry in entries {
            let timestamp = entry.get("timestamp").and_then(Value::as_u64).unwrap_or(0);
            let level = entry.get("level").and_then(Value::as_str).unwrap_or("");
            let target = entry.get("target").and_then(Value::as_str).unwrap_or("");
            let message = entry.get("message").and_then(Value::as_str).unwrap_or("");
            out.push_str(&format!("{timestamp} {level} {target} {message}\n"));
        }
        Ok(out)
    }

    fn supports_read_logs(&self) -> bool {
        true
    }
}

#[async_trait]
impl UpgradeFirmware for HeatpunkMiner {
    // Firmware update is not wired up yet; heatpunkOS supports an arm/upload
    // flow under /api/v0 but it is outside this integration's scope.
    fn supports_prepare_firmware(&self) -> bool {
        false
    }

    fn supports_upgrade_firmware(&self) -> bool {
        false
    }

    fn supports_auto_upgrade_firmware(&self) -> bool {
        false
    }

    fn supports_check_firmware_update_with_client(&self) -> bool {
        false
    }

    fn supports_check_firmware_update(&self) -> bool {
        false
    }

    async fn upgrade_firmware(&self, _image: FirmwareImage) -> anyhow::Result<bool> {
        bail!("Firmware upgrade is not supported by this heatpunkOS backend yet")
    }

    async fn check_firmware_update(&self) -> anyhow::Result<FirmwareStats> {
        bail!("Checking for firmware updates is not supported by this heatpunkOS backend yet")
    }
}

#[async_trait]
impl RestoreStockOs for HeatpunkMiner {
    // Restoring the manufacturer OS is not exposed by heatpunkOS.
}

#[async_trait]
impl SupportsPoolsConfig for HeatpunkMiner {
    async fn get_pools_config(&self) -> anyhow::Result<Vec<PoolGroupConfig>> {
        Ok(self
            .get_pools()
            .await
            .into_iter()
            .map(PoolGroupConfig::from)
            .collect())
    }

    async fn set_pools_config(&self, config: Vec<PoolGroupConfig>) -> anyhow::Result<bool> {
        let pools: Vec<_> = config.into_iter().flat_map(|group| group.pools).collect();
        if pools.is_empty() {
            bail!("heatpunkOS expects at least one pool");
        }
        let primary = pools.first().map(|p| p.url.to_string()).unwrap_or_default();
        let secondary = pools.get(1).map(|p| p.url.to_string()).unwrap_or_default();
        let fallback = pools.get(2).map(|p| p.url.to_string()).unwrap_or_default();
        let user_worker = pools
            .first()
            .map(|p| p.username.clone())
            .unwrap_or_default();
        let password = pools
            .iter()
            .map(|p| p.password.as_str())
            .find(|p| !p.is_empty() && *p != "x")
            .map(str::to_string);

        let mut body = json!({
            "primary": primary,
            "secondary": secondary,
            "fallback": fallback,
            "user_worker": user_worker,
        });
        if let Some(password) = password {
            body["password"] = json!(password);
        }
        self.web.patch_pool(body).await?;
        Ok(true)
    }

    fn supports_pools_config(&self) -> bool {
        true
    }
}

#[async_trait]
impl SupportsScalingConfig for HeatpunkMiner {
    fn supports_scaling_config(&self) -> bool {
        false
    }
}

#[async_trait]
impl SupportsTemperatureConfig for HeatpunkMiner {
    // Thermal thresholds are editable through /api/v0/fan, but asic-rs'
    // temperature config surface is not mapped here yet.
}

#[async_trait]
impl SupportsTimezoneConfig for HeatpunkMiner {
    // Not exposed by heatpunkOS.
}

#[async_trait]
impl SupportsTuningConfig for HeatpunkMiner {
    async fn set_tuning_config(
        &self,
        config: TuningConfig,
        _scaling_config: Option<asic_rs_core::config::scaling::ScalingConfig>,
    ) -> anyhow::Result<bool> {
        match config.target {
            TuningTarget::Power(power) => {
                self.web.set_power_target(power.as_watts()).await?;
                Ok(true)
            }
            _ => bail!("heatpunkOS only supports power-target tuning"),
        }
    }

    fn parse_tuning_config(
        &self,
        data: &HashMap<ConfigField, Value>,
    ) -> anyhow::Result<TuningConfig> {
        let root = data
            .get(&ConfigField::Tuning)
            .context("heatpunkOS did not return power configuration")?;
        let watts = as_f64(root.get("target_watts"))
            .filter(|w| *w > 0.0)
            .context("heatpunkOS did not report a power target")?;
        Ok(TuningConfig::new(TuningTarget::Power(Power::from_watts(watts))))
    }

    fn supports_tuning_config(&self) -> bool {
        true
    }
}

#[async_trait]
impl SupportsFanConfig for HeatpunkMiner {
    async fn set_fan_config(&self, config: FanConfig) -> anyhow::Result<bool> {
        let body = match config {
            FanConfig::Auto { target_temp, idle_speed } => {
                let mut body = json!({ "mode": "auto", "target_c": target_temp });
                if let Some(min_pct) = idle_speed {
                    let min_pct = min_pct.clamp(1, 100);
                    body["min_pct"] = json!(min_pct);
                }
                body
            }
            FanConfig::Manual { fan_speed } => {
                if !(1..=100).contains(&fan_speed) {
                    bail!("heatpunkOS manual fan speed must be between 1 and 100 percent");
                }
                json!({ "mode": "manual", "pct": fan_speed })
            }
        };
        self.web.patch_fan(body).await?;
        Ok(true)
    }

    fn parse_fan_config(&self, data: &HashMap<ConfigField, Value>) -> anyhow::Result<FanConfig> {
        let root = data
            .get(&ConfigField::Fan)
            .context("heatpunkOS did not return fan configuration")?;
        let mode = root
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        if mode.eq_ignore_ascii_case("manual") {
            let fan_speed = as_u64(root.get("manual_percent"))
                .or_else(|| as_u64(root.get("speed_percent")))
                .context("heatpunkOS did not report the manual fan speed")?;
            Ok(FanConfig::Manual { fan_speed })
        } else {
            let target_temp = as_f64(root.get("target_c"))
                .context("heatpunkOS did not report the fan target temperature")?;
            let idle_speed = as_u64(root.get("min_percent"));
            Ok(FanConfig::Auto {
                target_temp,
                idle_speed,
            })
        }
    }

    fn supports_fan_config(&self) -> bool {
        true
    }
}

impl HasAuth for HeatpunkMiner {
    fn set_auth(&mut self, auth: MinerAuth) {
        self.web.set_auth(auth);
    }
}

impl HasDefaultAuth for HeatpunkMiner {}

impl Validate for HeatpunkMiner {
    type Firmware = HeatpunkOsFirmware;

    fn validate(_version: Option<&Version>) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use asic_rs_core::test::api::MockAPIClient;
    use serde_json::json;

    fn web_response(body: &str) -> WebResponse<'_> {
        WebResponse {
            body,
            auth_header: "",
            algo_header: "",
            redirect_header: "",
            status: 200,
        }
    }

    #[test]
    fn identify_web_matches_heatpunkos_title() {
        let fw = HeatpunkOsFirmware;
        assert!(fw.identify_web(&web_response(
            "<!DOCTYPE html><html><head><title>heatpunkOS</title></head></html>"
        )));
        assert!(!fw.is_stock());
    }

    #[test]
    fn identify_web_ignores_braiins_os_help_text() {
        let fw = HeatpunkOsFirmware;
        assert!(!fw.identify_web(&web_response(
            "<html><title>some other UI</title><body>help text mentioning Braiins OS</body></html>"
        )));
        assert!(!fw.identify_web(&web_response(
            "<html><body>Braiins OS</body></html>"
        )));
    }

    #[test]
    fn identify_matches_heatpunkos_but_not_braiins_body() {
        let fw = HeatpunkOsFirmware;
        assert!(fw.identify_web(&web_response(
            "<html><head><title>heatpunkOS</title></head><body>Braiins OS</body></html>"
        )));
        assert!(!fw.identify_web(&web_response(
            "<html><head><title>Braiins OS</title></head></html>"
        )));
    }

    #[test]
    fn parse_version_normalizes_short_versions() {
        assert_eq!(
            parse_version(&json!({"version": "0.1.0"})),
            Some(Version::new(0, 1, 0))
        );
        assert_eq!(
            parse_version(&json!({"version": "v1.2"})),
            Some(Version::new(1, 2, 0))
        );
        assert_eq!(parse_version(&json!({"version": "not-a-version"})), None);
    }

    #[test]
    fn model_comes_from_board_telemetry() {
        let model = HeatpunkModel::from_miner_json(&json!({
            "boards": [{
                "model": "Antminer S9",
                "fans": [{"name": "fan1"}, {"name": "fan2"}],
                "power_estimate": {"chips": 63}
            }]
        }));
        assert_eq!(model.name, "S9");
        assert_eq!(model.hardware.board_count(), Some(1));
        assert_eq!(model.hardware.total_chips(), Some(63));
        assert_eq!(model.hardware.fans, Some(2));
    }

    #[test]
    fn registry_prefers_heatpunkos_over_braiins() {
        let registry = heatpunk_registry();
        let response = web_response(
            "<html><title>heatpunkOS</title><body>help: Braiins OS</body></html>",
        );
        let found = registry.iter().find(|fw| fw.identify_web(&response));
        assert_eq!(found.map(|fw| fw.to_string()).as_deref(), Some("heatpunkOS"));
    }

    #[tokio::test]
    async fn collector_parses_live_shaped_telemetry() {
        let ip: IpAddr = "192.0.2.126".parse().unwrap();
        let model = HeatpunkModel::from_miner_json(&json!({
            "boards": [{
                "model": "Antminer S9",
                "fans": [{"name": "fan1", "rpm": 1140}, {"name": "fan2", "rpm": 1200}],
                "power_estimate": {"chips": 63, "power_w": 185.48}
            }]
        }));
        let miner = HeatpunkMiner::new(ip, model, Some(Version::new(0, 1, 0)));

        let client = MockAPIClient::new(HashMap::from([
            (
                CMD_MINER,
                json!({
                    "uptime_secs": 2055,
                    "hashrate": 1436518525871u64,
                    "paused": false,
                    "boards": [{
                        "name": "s9",
                        "model": "Antminer S9",
                        "fans": [
                            {"name": "fan1", "rpm": 1140, "percent": 30},
                            {"name": "fan2", "rpm": 1200, "percent": 30}
                        ],
                        "temperatures": [{"name": "J6", "temperature_c": 76.625}],
                        "powers": [],
                        "threads": [
                            {"name": "J6", "hashrate": 0, "is_active": true, "is_detected": true},
                            {"name": "J7", "hashrate": 0, "is_active": false, "is_detected": false}
                        ],
                        "thermal": {"voltage_target_v": 8.35},
                        "power_estimate": {"power_w": 185.47984, "chips": 63, "pll_mhz": 274}
                    }]
                }),
            ),
            (CMD_VERSION, json!({"version": "0.1.0"})),
            (
                CMD_SYSTEM,
                json!({"hostname": "heatpunk", "mac": "aa:bb:cc:dd:ee:ff", "auth_enabled": false}),
            ),
            (CMD_POWER, json!({"target_watts": 500, "power_target_pct": 100})),
            (
                CMD_POOL,
                json!({
                    "config": {
                        "primary": "192.0.2.1:23334",
                        "secondary": "mine.ocean.xyz:3334",
                        "fallback": "",
                        "user_worker": "bc1qtest.heatpunk"
                    },
                    "runtime": {
                        "pools": [
                            {"name": "primary", "url": "192.0.2.1:23334", "up": true, "active": true},
                            {"name": "secondary", "url": "mine.ocean.xyz:3334", "up": true, "active": false}
                        ],
                        "active": 0
                    }
                }),
            ),
        ]));

        let mut collector = DataCollector::new_with_client(&miner, &client);
        let fields = vec![
            DataField::Hashboards,
            DataField::Chips,
            DataField::Hashrate,
            DataField::Fans,
            DataField::Wattage,
            DataField::Uptime,
            DataField::IsMining,
            DataField::OperatingState,
            DataField::Messages,
            DataField::Mac,
            DataField::Hostname,
            DataField::FirmwareVersion,
            DataField::ApiVersion,
            DataField::TuningPercent,
            DataField::TuningTarget,
            DataField::TuningCapabilities,
            DataField::Pools,
        ];
        let data = collector.collect(&fields).await;
        let parsed = miner.parse_data(data);

        assert_eq!(parsed.device_info.firmware, "heatpunkOS");
        assert_eq!(parsed.device_info.make, "Heatpunk");
        assert_eq!(parsed.device_info.model, "S9");
        assert_eq!(parsed.ip, ip);
        assert_eq!(parsed.mac.unwrap().to_string().to_ascii_lowercase(), "aa:bb:cc:dd:ee:ff");
        assert_eq!(parsed.hostname.as_deref(), Some("heatpunk"));
        assert_eq!(parsed.firmware_version.as_deref(), Some("0.1.0"));
        assert_eq!(parsed.hashrate.unwrap().as_unit(HashRateUnit::TeraHash).value, 1.436518525871);
        assert!((parsed.wattage.unwrap().as_watts() - 185.47984).abs() < 0.001);
        assert_eq!(parsed.fans.len(), 2);
        assert_eq!(parsed.fans[0].rpm.unwrap().as_rpm(), 1140.0);
        assert_eq!(parsed.hashboards.len(), 2);
        assert_eq!(parsed.hashboards[0].working_chips, Some(63));
        assert_eq!(parsed.hashboards[0].active, Some(true));
        assert_eq!(parsed.hashboards[1].active, Some(false));
        assert_eq!(
            parsed.hashboards[0].outlet_chip_temperature.unwrap().as_celsius(),
            76.625
        );
        assert!(parsed.is_mining);
        assert_eq!(parsed.uptime, Some(Duration::from_secs(2055)));
        assert!(matches!(
            parsed.tuning_target,
            Some(TuningTarget::Power(p)) if (p.as_watts() - 500.0).abs() < 0.001
        ));
        assert_eq!(parsed.pools.len(), 1);
        assert_eq!(parsed.pools[0].pools.len(), 2);
        assert_eq!(parsed.pools[0].pools[0].active, Some(true));
    }

    #[tokio::test]
    async fn pause_resume_and_power_use_v0_endpoints() {
        let server = mock_server(vec![
            ("PATCH", "/api/v0/miner", json!({"paused": true})),
            ("PATCH", "/api/v0/miner", json!({"paused": false})),
            ("PATCH", "/api/v0/power", json!({"saved": true})),
            ("POST", "/api/v0/actions/identify", json!({"ok": true})),
        ])
        .await;
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let model = HeatpunkModel::new("S9", MinerHardware::default());
        let miner = HeatpunkMiner::with_port(ip, model, server.port);

        assert!(miner.supports_pause());
        assert!(miner.pause(None).await.unwrap());
        assert!(miner.resume(None).await.unwrap());
        assert!(
            miner
                .set_tuning_config(TuningConfig::new(TuningTarget::from_watts(500.0)), None)
                .await
                .unwrap()
        );
        assert!(miner.identify(5).await.unwrap());

        let request_log = server.requests.await.unwrap();
        for expected in request_log.lines() {
            assert!(expected.starts_with("PATCH /api/v0/miner") || expected.starts_with("PATCH /api/v0/power") || expected.starts_with("POST /api/v0/actions/identify"), "unexpected request: {expected}");
        }
        server.task.abort();
    }

    #[tokio::test]
    #[ignore = "requires live heatpunkOS miner; set HEATPUNK_MINER_IP"]
    async fn live_scan_identifies_heatpunkos() {
        let ip_str = std::env::var("HEATPUNK_MINER_IP").expect("HEATPUNK_MINER_IP");
        let ip: IpAddr = ip_str.parse().unwrap();
        let registry = heatpunk_registry();
        let factory = asic_rs::MinerFactory::new().with_firmwares(registry);
        let miner = factory
            .get_miner(ip)
            .await
            .expect("factory error")
            .expect("miner not found");
        let data = miner.get_data().await;
        println!("{}", serde_json::to_string_pretty(&data).unwrap());
        assert_eq!(data.device_info.firmware, "heatpunkOS");
        assert!(data.hashrate.is_some());
        assert!(!data.hashboards.is_empty());
    }

    // Minimal HTTP server used to assert request paths/methods.
    struct MockServer {
        port: u16,
        requests: tokio::sync::oneshot::Receiver<String>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn mock_server(expected: Vec<(&'static str, &'static str, Value)>) -> MockServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut log = String::new();
            for (method, path, body) in expected {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("").to_string();
                log.push_str(&first);
                log.push('\n');
                assert_eq!(first, format!("{method} {path} HTTP/1.1"));
                let body_str = body.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body_str.len(),
                    body_str
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
            }
            let _ = tx.send(log);
        });
        MockServer {
            port,
            requests: rx,
            task,
        }
    }
}
