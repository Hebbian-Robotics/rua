use std::{
    io::{BufRead, Read, Write},
    path::Path,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use esp_idf_svc::{
    eventloop::EspSystemEventLoop,
    hal::modem::WifiModemPeripheral,
    nvs::{EspDefaultNvsPartition, EspNvs},
    sntp::EspSntp,
    sys,
    wifi::{AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi},
};
use serde::{Deserialize, Serialize};

pub const ASSET_DIRECTORY: &str = "/rua";

#[derive(Deserialize, Serialize)]
pub struct Settings {
    ssid: String,
    password: String,
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential: Option<uuid::Uuid>,
    #[serde(default, skip_serializing)]
    pairing_code: Option<uuid::Uuid>,
}

impl Settings {
    pub fn load(storage: &EspNvs<esp_idf_svc::nvs::NvsDefault>) -> Result<Self> {
        let mut buffer = [0; 1024];
        if let Some(saved) = storage.get_str("settings", &mut buffer)? {
            return Ok(serde_json::from_str(saved)?);
        }
        println!(
            "Enter JSON with ssid, password, endpoint, and either pairing_code or credential over USB."
        );
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().take(1024).read_line(&mut line)?;
        ensure!(
            line.ends_with('\n'),
            "Settings must fit on one line (up to 1024 bytes)"
        );
        let settings: Self = serde_json::from_str(&line).context("Invalid controller settings")?;
        settings.endpoint()?;
        ensure!(
            settings.credential.is_some() != settings.pairing_code.is_some(),
            "Supply either a pairing code or a controller credential"
        );
        Ok(settings)
    }

    pub async fn enroll(
        &mut self,
        storage: &mut EspNvs<esp_idf_svc::nvs::NvsDefault>,
        endpoint: tonic::transport::Endpoint,
    ) -> Result<String> {
        let credential = match (&self.credential, self.pairing_code) {
            (Some(credential), None) => *credential,
            (None, Some(code)) => {
                hebbian_rua_controller_cloud::redeem_controller_pairing_code(endpoint, code).await?
            }
            _ => anyhow::bail!("Supply either a pairing code or a controller credential"),
        };
        self.credential = Some(credential);
        self.pairing_code = None;
        let serialized = serde_json::to_string(self)?;
        let mut previous = [0; 1024];
        if storage.get_str("settings", &mut previous)? != Some(serialized.as_str()) {
            storage.set_str("settings", &serialized)?;
        }
        Ok(credential.to_string())
    }

    pub fn endpoint(&self) -> Result<tonic::transport::Endpoint> {
        use tonic::transport::{ClientTlsConfig, Endpoint};

        let endpoint = Endpoint::from_shared(self.endpoint.clone())?;
        ensure!(
            endpoint.uri().scheme_str() == Some("https"),
            "The controller endpoint must use HTTPS"
        );
        Ok(endpoint.tls_config(ClientTlsConfig::new().with_webpki_roots())?)
    }

    pub fn connect_wifi<'a>(
        &self,
        modem: impl WifiModemPeripheral + 'a,
        nvs: EspDefaultNvsPartition,
    ) -> Result<BlockingWifi<EspWifi<'a>>> {
        let events = EspSystemEventLoop::take()?;
        let mut wifi = BlockingWifi::wrap(EspWifi::new(modem, events.clone(), Some(nvs))?, events)?;
        let ssid = self
            .ssid
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("Wi-Fi SSID is too long"))?;
        let password = self
            .password
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("Wi-Fi password is too long"))?;
        wifi.set_configuration(&Configuration::Client(ClientConfiguration {
            ssid,
            password,
            auth_method: AuthMethod::WPA2Personal,
            ..Default::default()
        }))?;
        wifi.start()?;
        wifi.connect()?;
        wifi.wait_netif_up()?;
        Ok(wifi)
    }
}

pub fn synchronize_clock() -> Result<EspSntp<'static>> {
    let service = EspSntp::new_default()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        < 1_700_000_000
    {
        ensure!(
            std::time::Instant::now() < deadline,
            "SNTP did not set the clock"
        );
        thread::sleep(Duration::from_millis(100));
    }
    Ok(service)
}

pub struct AssetVolume(sys::wl_handle_t);

impl AssetVolume {
    pub fn mount() -> Result<Self> {
        let mount = sys::esp_vfs_fat_mount_config_t {
            format_if_mount_failed: true,
            max_files: 8,
            allocation_unit_size: 4096,
            ..Default::default()
        };
        let mut handle = 0;
        #[expect(unsafe_code, reason = "ESP-IDF wear-levelled FAT volume management")]
        // SAFETY: The mount settings and output handle live through this synchronous call.
        let mount_status = unsafe {
            sys::esp_vfs_fat_spiflash_mount_rw_wl(
                c"/rua".as_ptr(),
                c"rua".as_ptr(),
                &mount,
                &mut handle,
            )
        };
        sys::esp!(mount_status)?;
        let volume = Self(handle);
        let assets = Path::new(ASSET_DIRECTORY).join("assignment");
        if assets.exists() {
            std::fs::remove_dir_all(assets)?;
        }
        Ok(volume)
    }
}

impl Drop for AssetVolume {
    fn drop(&mut self) {
        #[expect(unsafe_code, reason = "ESP-IDF wear-levelled FAT volume management")]
        // SAFETY: This handle belongs to the mounted volume and is released once here.
        unsafe {
            sys::esp_vfs_fat_spiflash_unmount_rw_wl(c"/rua".as_ptr(), self.0)
        };
    }
}
