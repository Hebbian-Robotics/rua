mod error;
mod model_tools;
mod server;
use hebbian_rua::ConciseOptions;
use hebbian_rua::contracts::{DEGREES_PER_RADIAN, MILLIMETRES_PER_METRE};
use pyo3::prelude::*;
use pythonize::{depythonize, pythonize};

#[pyfunction]
fn model_response<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let response = hebbian_rua::model_response(depythonize(value)?);
    Ok(pythonize(value.py(), &response)?)
}

#[pyfunction(signature = (value, *, keep_server_context = false))]
fn concise_output<'py>(
    value: &Bound<'py, PyAny>,
    keep_server_context: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let response = hebbian_rua::concise_output(
        depythonize(value)?,
        ConciseOptions {
            keep_server_context,
        },
    );
    Ok(pythonize(value.py(), &response)?)
}

#[pyfunction(signature = (value, *, keep_server_context = false))]
fn concise_response<'py>(
    value: &Bound<'py, PyAny>,
    keep_server_context: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let response = hebbian_rua::concise_response_with(
        depythonize(value)?,
        ConciseOptions {
            keep_server_context,
        },
    );
    Ok(pythonize(value.py(), &response)?)
}

#[pymodule(name = "_native")]
fn native(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("MILLIMETRES_PER_METRE", MILLIMETRES_PER_METRE)?;
    module.add("DEGREES_PER_RADIAN", DEGREES_PER_RADIAN)?;
    module.add("HttpError", module.py().get_type::<error::HttpError>())?;
    module.add(
        "CommandRefused",
        module.py().get_type::<error::CommandRefused>(),
    )?;
    module.add(
        "CommandIncomplete",
        module.py().get_type::<error::CommandIncomplete>(),
    )?;
    module.add(
        "MissingCamera",
        module.py().get_type::<error::MissingCamera>(),
    )?;
    module.add_class::<model_tools::NativeTools>()?;
    module.add_function(wrap_pyfunction!(model_tools::tool_catalog, module)?)?;
    module.add_class::<server::NativeRuaClient>()?;
    module.add_class::<server::NativeInteractiveJob>()?;
    module.add_class::<server::Telemetry>()?;
    module.add_function(wrap_pyfunction!(model_response, module)?)?;
    module.add_function(wrap_pyfunction!(concise_response, module)?)?;
    module.add_function(wrap_pyfunction!(concise_output, module)?)?;
    Ok(())
}
