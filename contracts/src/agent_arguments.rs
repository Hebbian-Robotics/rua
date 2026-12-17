//! Conversion of model tool arguments to server requests.

use serde_json::Value;

use crate::{MODEL_INPUT_UNITS, ModelInputUnit};

/// Convert explicit robot tool units and inferred variant tags into server JSON.
///
/// # Errors
/// Returns an error for unlabeled server units, invalid numeric conversions,
/// or a pose goal missing its orientation.
pub fn normalize_robot_tool_arguments(mut arguments: Value) -> Result<Value, String> {
    convert_model_arguments_to_server_units(&mut arguments)?;
    normalize_arguments(&mut arguments)?;
    if let Some(steps) = arguments.get_mut("steps") {
        crate::tag_job_actions(steps);
    }
    Ok(arguments)
}

// CONSTRAINT: Model-facing units are converted before server variants are parsed.
fn convert_model_arguments_to_server_units(value: &mut Value) -> Result<(), String> {
    match value {
        Value::Object(object) => {
            for ModelInputUnit { server_field, .. } in MODEL_INPUT_UNITS {
                if object.contains_key(server_field) {
                    return Err(format!("use explicit model units for {server_field}"));
                }
            }
            for (key, child) in &mut *object {
                if matches!(key.as_str(), "arms" | "goals")
                    && let Value::Object(targets) = child
                {
                    for target in targets.values_mut() {
                        convert_model_arguments_to_server_units(target)?;
                    }
                } else {
                    convert_model_arguments_to_server_units(child)?;
                }
            }
            for ModelInputUnit {
                model_field,
                server_field,
                scale_to_server,
            } in MODEL_INPUT_UNITS
            {
                if let Some(mut field) = object.remove(model_field) {
                    scale_argument(&mut field, scale_to_server)?;
                    object.insert(server_field.into(), field);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                convert_model_arguments_to_server_units(item)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
    Ok(())
}

fn scale_argument(value: &mut Value, factor: f64) -> Result<(), String> {
    match value {
        Value::Array(items) => {
            for item in items {
                scale_argument(item, factor)?;
            }
        }
        Value::Number(number) => {
            let scaled = number
                .as_f64()
                .and_then(|number| serde_json::Number::from_f64(number * factor))
                .ok_or("model unit conversion requires finite numbers")?;
            *number = scaled;
        }
        Value::Null | Value::Bool(_) | Value::String(_) | Value::Object(_) => {}
    }
    Ok(())
}

// CONSTRAINT: The server uses tagged variants while models may omit tags whose fields identify them.
fn normalize_arguments(value: &mut Value) -> Result<(), String> {
    match value {
        Value::Object(object) => {
            if let Some(at) = object.get_mut("at") {
                normalize_movement(at);
            }
            if let Some(goal) = object.get_mut("goal") {
                normalize_movement(goal);
                if goal.get("kind").and_then(Value::as_str) == Some("pose")
                    && goal.get("orientation").is_none()
                {
                    return Err("A pose goal requires an orientation".into());
                }
            }
            if let Some(Value::Object(targets)) = object.get_mut("goals") {
                for target in targets.values_mut() {
                    normalize_movement(target);
                }
            }
            if let Some(Value::Object(orientation)) = object.get_mut("orientation")
                && !orientation.contains_key("kind")
            {
                let kind = if orientation.contains_key("quaternion") {
                    Some("quaternion")
                } else if orientation.contains_key("approach") {
                    Some("grasp")
                } else {
                    None
                };
                if let Some(kind) = kind {
                    orientation.insert("kind".into(), Value::String(kind.into()));
                }
            }
            for child in object.values_mut() {
                normalize_arguments(child)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_arguments(item)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
    Ok(())
}

fn normalize_movement(value: &mut Value) {
    if let Value::Object(goal) = value
        && !goal.contains_key("kind")
    {
        let kind = if goal.contains_key("joints") {
            Some("joints")
        } else if goal.contains_key("position") {
            Some("pose")
        } else {
            None
        };
        if let Some(kind) = kind {
            goal.insert("kind".into(), Value::String(kind.into()));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tool_input_units_match_the_server_contract() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/model-input-units.json"))
                .unwrap();
        let mut arguments = fixture["arguments"].clone();
        super::convert_model_arguments_to_server_units(&mut arguments).unwrap();
        assert_eq!(arguments, fixture["server_command"]);
    }
}
