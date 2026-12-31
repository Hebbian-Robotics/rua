use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Result, ensure};
use hebbian_contracts::{
    ControllerDeploymentMode, ControllerProvisioning, Identifier, ProvisionedControlGroup,
    SecretFile,
};
use serde::Deserialize;
use uuid::Uuid;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnrollmentSlot {
    pub endpoint: String,
    pub workspace_id: Option<Uuid>,
    address: SocketAddr,
    tls_certificate: SecretFile,
    tls_key: SecretFile,
    media_address: Option<SocketAddr>,
    profile: String,
    profile_control_group: String,
}

impl EnrollmentSlot {
    pub(crate) fn provisioning(&self, controller: &str) -> Result<ControllerProvisioning> {
        let group = Identifier::try_from(controller.to_owned()).map_err(anyhow::Error::msg)?;
        let profile = ProvisionedControlGroup::Profile {
            profile: self.profile.clone(),
            profile_control_group: self.profile_control_group.clone(),
            mirror_serial: None,
            base_pose: None,
            relative_to: None,
        };
        Ok(ControllerProvisioning {
            deployment: ControllerDeploymentMode::Remote {
                address: self.address,
                tls_certificate: self.tls_certificate.clone(),
                tls_key: self.tls_key.clone(),
                pairing_code_file: None,
                pairing_issuer_credential_env: None,
            },
            control_groups: [(group, profile)].into(),
            media_address: self.media_address,
            storage_id: None,
            camera_publish_issuer: hebbian_contracts::CameraPublishIssuer::RequireGateway,
            cameras: std::collections::BTreeMap::new(),
            usb_cameras: std::collections::BTreeMap::new(),
        })
    }
}

pub(crate) struct EnrollmentPool {
    pub slots: Vec<EnrollmentSlot>,
}

impl EnrollmentPool {
    pub(crate) fn new(
        mut slots: Vec<EnrollmentSlot>,
        files_directory: &Path,
        default_media_address: SocketAddr,
    ) -> Result<Self> {
        let mut endpoints = HashSet::new();
        let mut addresses = HashSet::new();
        let mut media_ports = HashSet::new();
        for slot in &mut slots {
            let endpoint = reqwest::Url::parse(&slot.endpoint)?;
            ensure!(
                endpoint.scheme() == "https"
                    && endpoint.username().is_empty()
                    && endpoint.password().is_none()
                    && endpoint.path() == "/"
                    && endpoint.query().is_none()
                    && endpoint.fragment().is_none(),
                "Each enrollment endpoint must be an HTTPS origin"
            );
            slot.endpoint = endpoint.origin().ascii_serialization();
            ensure!(
                slot.address.port() != 0
                    && addresses.insert(slot.address)
                    && endpoints.insert(endpoint),
                "Each enrollment slot needs its own fixed listener and public endpoint"
            );
            let media_address = slot.media_address.unwrap_or(default_media_address);
            ensure!(
                slot.media_address.is_none()
                    || (media_address.ip().is_loopback() && media_address.port() != 0),
                "Enrollment media_address must use a loopback address and a nonzero port"
            );
            // WHY: Provisioning reserves the port even for a controller without cameras.
            ensure!(
                media_ports.insert(media_address.port()),
                "Each enrollment slot needs its own media port. Set a distinct media_address for {}",
                slot.endpoint
            );
            for file in [&slot.tls_certificate, &slot.tls_key] {
                ensure!(
                    files_directory.join(file.as_str()).is_file(),
                    "Missing enrollment TLS file"
                );
            }
        }
        Ok(Self { slots })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(port: u16, media_address: Option<&str>) -> Result<EnrollmentSlot> {
        Ok(serde_json::from_value(serde_json::json!({
            "address": format!("127.0.0.1:{port}"),
            "endpoint": format!("https://localhost:{port}"),
            "tls_certificate": "controller-loopback-test-cert.pem",
            "tls_key": "controller-loopback-test-key.pem",
            "profile": "turntable.toml",
            "profile_control_group": "turntable",
            "media_address": media_address
        }))?)
    }

    #[test]
    fn enrollment_reserves_effective_media_ports_before_allocating_controllers() -> Result<()> {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let default_address = "127.0.0.1:8781".parse()?;
        let pool = |first, second| {
            EnrollmentPool::new(
                vec![slot(8793, first)?, slot(8794, second)?],
                &fixtures,
                default_address,
            )
        };
        pool(None, Some("127.0.0.1:8782"))?;
        assert!(pool(None, None).is_err());
        assert!(pool(None, Some("127.0.0.1:8781")).is_err());
        assert!(pool(Some("127.0.0.1:8782"), Some("[::1]:8782")).is_err());
        assert!(pool(None, Some("0.0.0.0:8782")).is_err());
        assert!(pool(None, Some("127.0.0.1:0")).is_err());
        Ok(())
    }
}
