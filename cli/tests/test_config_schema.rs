// Copyright 2025 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use itertools::Itertools as _;

use crate::common::default_config_from_schema;

fn load_schema_validator() -> jsonschema::Validator {
    let schema = serde_json::from_str(include_str!("../src/config-schema.json"))
        .expect("`config-schema.json` to be valid JSON");
    jsonschema::validator_for(&schema).expect("`config-schema.json` to be a valid schema")
}

fn assert_valid_config(validator: &jsonschema::Validator, config: &serde_json::Value, what: &str) {
    let evaluation = validator.evaluate(config);
    if !evaluation.flag().valid {
        panic!(
            "Failed to validate {what}:\n{}",
            evaluation
                .iter_errors()
                .map(|err| format!("* {}: {}", err.instance_location, err.error))
                .join("\n")
        );
    }
}

#[test]
fn test_config_schema_default_values_are_consistent_with_schema() {
    let validator = load_schema_validator();
    let schema_defaults = default_config_from_schema();
    assert_valid_config(&validator, &schema_defaults, "the schema defaults");
}

#[test]
fn test_frontend_default_config_layers_are_valid() {
    // Validate via `default_config_layers()` rather than in `datatest_runner`
    // so `datatest_runner` doesn't reach outside the `jj-cli` crate directory.
    let validator = load_schema_validator();
    for (i, layer) in jj_frontend::config_util::default_config_layers()
        .into_iter()
        .enumerate()
    {
        let config_toml = layer.data.to_string();
        let config = toml_edit::de::from_str(&config_toml).unwrap();
        assert_valid_config(
            &validator,
            &config,
            &format!("jj-frontend default config layer {i}"),
        );
    }
}
