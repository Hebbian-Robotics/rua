use hebbian_rua_controller::control_loop::Report;
use hebbian_rua_controller::hardware::millisecond_percentiles;

pub(crate) fn print_timing(control_group: &str, report: &Report, bus: Option<serde_json::Value>) {
    let mut timing = millisecond_percentiles(&report.cycle_microseconds);
    timing.insert("control_group".to_owned(), control_group.into());
    timing.insert("cycles".to_owned(), report.cycle_microseconds.len().into());
    timing.insert("overruns".to_owned(), report.overruns.into());
    timing.insert("tripped".to_owned(), report.trip.clone().into());
    if let Some(bus) = bus {
        timing.insert("bus".to_owned(), bus);
    }
    if let Some(trace) = &report.trace {
        timing.insert(
            "trace".to_owned(),
            serde_json::json!({
                "path": trace.path,
                "segments": trace.segments,
                "written": trace.written,
                "dropped": trace.dropped,
                "error": trace.error,
            }),
        );
    }
    println!("{}", serde_json::Value::Object(timing));
}
