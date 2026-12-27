use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let schema = match arguments.as_slice() {
        [kind] if kind == "--group-configuration" => hebbian_rua_schema::group_configuration_json(),
        [kind] if kind == "--observation" => hebbian_rua_schema::observation_json(),
        [kind] if kind == "--sim-plant" => hebbian_rua_schema::sim_plant_json(),
        [kind, server_version] if kind == "--openapi" => {
            hebbian_rua_schema::openapi_json(server_version)
        }
        _ => {
            eprintln!(
                "Usage: hebbian-rua-schema --observation | --sim-plant | --group-configuration | --openapi SERVER_VERSION"
            );
            return ExitCode::FAILURE;
        }
    };
    print!("{schema}");
    ExitCode::SUCCESS
}
