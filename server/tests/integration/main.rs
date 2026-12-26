mod camera_forwarding;
mod controller_process;
mod controller_recording;
mod openapi;
mod status;
mod viewer;
mod workspace_auth;

// WHY: Controllers are records in the configuration store. Tests provision
// them the way an operator writing a configuration directory would.
mod controller_records {
    use std::path::Path;

    pub(crate) fn write(
        configuration_directory: &Path,
        controllers: &serde_json::Value,
    ) -> anyhow::Result<()> {
        let folder = configuration_directory.join("controllers");
        std::fs::create_dir_all(&folder)?;
        let records = controllers
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Controllers are an object by name"))?;
        for (name, provisioning) in records {
            std::fs::write(
                folder.join(format!("{name}.json")),
                serde_json::to_vec(&serde_json::json!({
                    "controller": name,
                    "revision": 1,
                    "provisioning": provisioning,
                }))?,
            )?;
        }
        std::fs::write(folder.join("generation"), "1")?;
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
