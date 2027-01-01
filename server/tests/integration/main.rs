mod camera_forwarding;
mod controller_process;
mod controller_recording;
mod database;
mod openapi;
mod status;
mod viewer;
mod workspace_auth;

// WHY: Provision the shared server database before starting a controller, including
// for tests that run without the operator API.
mod controller_records {
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use std::path::Path;

    pub(crate) fn database_url(path: &Path) -> String {
        format!("sqlite://{}", path.display())
    }

    pub(crate) fn database(path: &Path) -> anyhow::Result<Connection> {
        let connection = Connection::open(path)?;
        connection.execute_batch(include_str!("../../src/database/configuration.sql"))?;
        Ok(connection)
    }

    pub(crate) fn write(database_path: &Path, controllers: &Value) -> anyhow::Result<()> {
        let mut database = database(database_path)?;
        let transaction = database.transaction()?;
        let records = controllers
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Controllers are an object by name"))?;
        for (name, provisioning) in records {
            let record = json!({"controller": name, "revision": 1, "provisioning": provisioning});
            transaction.execute(
                "INSERT INTO rua_controllers (controller_id, record) VALUES (?1, ?2)
                 ON CONFLICT (controller_id) DO UPDATE SET record = excluded.record",
                rusqlite::params![name, record.to_string()],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub(crate) async fn configure_enrollment(
        command: &mut tokio::process::Command,
        directory: &Path,
        checkout: &Path,
    ) -> anyhow::Result<()> {
        let address = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await?
            .local_addr()?;
        for file in [
            "controller-loopback-test-cert.pem",
            "controller-loopback-test-key.pem",
        ] {
            std::fs::copy(
                checkout.join("server/tests/fixtures").join(file),
                directory.join(file),
            )?;
        }
        for file in ["turntable.toml", "turntable.urdf"] {
            std::fs::copy(
                checkout.join("examples/rotary_joint").join(file),
                directory.join(file),
            )?;
        }
        let settings = directory.join("server.json");
        std::fs::write(
            &settings,
            serde_json::to_vec(&json!({"robot_enrollment": [{
                "address": address,
                "endpoint": "https://BENCH.example:443/",
                "tls_certificate": "controller-loopback-test-cert.pem",
                "tls_key": "controller-loopback-test-key.pem",
                "profile": "turntable.toml",
                "profile_control_group": "turntable"
            }]}))?,
        )?;
        command.arg("--config").arg(settings).env(
            "RUA_CONTROLLER_ROOT_KEY",
            hex::encode((0u8..32).collect::<Vec<_>>()),
        );
        Ok(())
    }

    // WHY: The control group profile every test controller drives without hardware.
    pub(crate) fn simulated_control_group(base_x: Option<f64>) -> serde_json::Value {
        let mut control_group = serde_json::json!({
            "source": "profile",
            "profile": "so101-sim-only-no-real-arm",
            "profile_control_group": "arm",
        });
        if let Some(x) = base_x {
            control_group["base_pose"] = serde_json::json!({"position_meters": [x, 0.0, 0.0]});
        }
        control_group
    }
}
