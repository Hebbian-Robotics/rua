use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let schema = match arguments.as_slice() {
        [kind] if kind == "--sim-plant" => hebbian_rua_schema::sim_plant_json(),
        [kind, station_version] if kind == "--openapi" => {
            hebbian_rua_schema::openapi_json(station_version)
        }
        _ => {
            eprintln!("Usage: hebbian-rua-schema --sim-plant | --openapi STATION_VERSION");
            return ExitCode::FAILURE;
        }
    };
    print!("{schema}");
    ExitCode::SUCCESS
}
