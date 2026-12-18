//! Immutable Python authoring surface. A literal is fixed unless wrapped in Parameter.
use crate::{
    invalid_input,
    json_codec::{to_python, to_value},
};
use pyo3::prelude::*;
use runtime::engine::configuration::{self as core, AgentSpec, Field};
use serde_json::{Value, json};
use std::sync::Arc;

fn setting(v: &mut Value) {
    if v.get("Parameter").is_none() && v.get("Fixed").is_none() {
        *v = json!({"Fixed":v.take()});
    }
}
fn settings(v: &mut Value, keys: &[&str]) {
    for key in keys {
        if let Some(item) = v.get_mut(*key) {
            setting(item)
        }
    }
}
fn nested_compaction(v: &mut Value) {
    if let Some(summary) = v.get_mut("Summary") {
        settings(summary, &["threshold"])
    }
}
fn model_config(v: &mut Value) {
    settings(v, &["reasoning", "provider", "harness", "provider_tools"]);
}
fn definition(mut v: Value) -> PyResult<AgentSpec> {
    if let Some(c) = v.get_mut("compaction") {
        nested_compaction(c);
        for path in ["/Fixed", "/Parameter/default"] {
            if let Some(mode) = c.pointer_mut(path) {
                nested_compaction(mode)
            }
        }
    }
    settings(
        &mut v,
        &[
            "compaction",
            "permissions",
            "capabilities",
            "application_tools",
            "skills",
            "delegates",
            "delegation_budget",
        ],
    );
    if let Some(c) = v.pointer_mut("/model/Fixed/config") {
        model_config(c)
    }
    for path in ["/model/Any/overrides", "/model/Listed/options"] {
        if let Some(models) = v.pointer_mut(path).and_then(Value::as_object_mut) {
            for c in models.values_mut() {
                model_config(c)
            }
        }
    }
    serde_json::from_value(v).map_err(invalid_input)
}

#[pyclass(name = "AgentConfig", frozen)]
pub struct Configuration(pub core::AgentConfig);
#[pymethods]
impl Configuration {
    #[new]
    fn new(spec: &Bound<'_, PyAny>) -> PyResult<Self> {
        let config = Arc::new(definition(to_value(spec)?)?).default_config();
        config.validate().map_err(invalid_input)?;
        Ok(Self(config))
    }
    #[getter]
    fn spec_hash(&self) -> &str {
        self.0.spec_hash()
    }
    #[getter]
    fn spec<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        to_python(py, &json!(self.0.spec()))
    }
    fn inspect<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        to_python(py, &json!(self.0.inspect()))
    }
    fn reset(&self, field: &str) -> PyResult<Self> {
        let field = serde_json::from_value(json!(field)).map_err(invalid_input)?;
        self.0.reset(field).map(Self).map_err(invalid_input)
    }
    fn select(&self, field: &str, value: &Bound<'_, PyAny>) -> PyResult<Self> {
        let field = serde_json::from_value(json!(field)).map_err(invalid_input)?;
        let mut v = to_value(value)?;
        if field == Field::Compaction {
            nested_compaction(&mut v)
        }
        macro_rules! select{($($f:ident=>$method:ident),+)=>{match field {
            $(Field::$f=>self.0.$method(serde_json::from_value(v).map_err(invalid_input)?)),+
        }}}
        select!(Model=>with_model,Reasoning=>with_reasoning,Provider=>with_provider,Harness=>with_harness,
            ProviderTools=>with_provider_tools,Compaction=>with_compaction,Threshold=>with_threshold,
            Permissions=>with_permissions,Capabilities=>with_capabilities,Tools=>with_tools,
            Skills=>with_skills,Delegates=>with_delegates,DelegationBudget=>with_delegation_budget)
            .map(Self).map_err(invalid_input)
    }
}
