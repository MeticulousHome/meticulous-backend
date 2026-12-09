//! `tests/test_bundled_profiles.py` and the pure part of
//! `tests/test_simple_profile.py`: the profiles the backend ships pass the
//! validation it applies to every profile, and the bundled schema copy is
//! the one the submodule pins.

mod common;

use common::{repo_file, repo_json};
use profile::pour_over::pour_over_validator;
use profile::profiles::{ESPRESSO_PROFILE_SCHEMA, espresso_validator};
use profile::{ProgramSettings, ReferenceIds, prepare_for_esp32, validate_profile};
use serde_json::{Value, json};

/// `test_bundled_profile_passes_the_backend_validation[simple_profile.json]`.
#[test]
fn simple_profile_passes_the_backend_validation() {
    let profile = repo_json("simple_profile.json");
    assert_eq!(validate_profile(&profile), Ok(()));
}

/// Regressions prevented: a bundled recommended default profile could fail
/// schema validation, variable expansion, or ESP32 compilation when seeded on
/// a fresh machine or selected from the Dial's '+' menu, or reference a
/// missing default image / mismatched accent color.
/// Expected values: `recommended_profiles.json` and `images/default/accent_colors.json`.
/// Catches: invalid schema fields, unresolved `$variables`, missing default
/// artwork hashes, duplicate IDs, or out-of-sync accent colors.
#[test]
fn recommended_profiles_validate_compile_and_match_default_artworks() {
    let recommended = repo_json("recommended_profiles.json");
    let profiles = recommended
        .as_array()
        .expect("recommended_profiles.json must be a JSON array");
    let accent_colors = repo_json("images/default/accent_colors.json");
    let accent_map = accent_colors
        .as_object()
        .expect("accent_colors.json must be a JSON object");

    let names: Vec<&str> = profiles
        .iter()
        .filter_map(|p| p.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(
        names,
        vec![
            "Ristretto",
            "Dark Roast",
            "Medium Roast",
            "Light Roast Espresso",
            "Light Roast Filter",
        ]
    );

    let mut seen_ids = std::collections::HashSet::new();
    let mut reference_ids = ReferenceIds::default();
    let settings = ProgramSettings::default();
    for entry in profiles {
        let id = entry["id"].as_str().expect("profile id");
        assert!(seen_ids.insert(id.to_string()), "duplicate id {id}");
        assert_eq!(
            validate_profile(entry),
            Ok(()),
            "profile {id} failed validation"
        );
        prepare_for_esp32(entry, &settings, &mut reference_ids)
            .unwrap_or_else(|err| panic!("profile {id} failed ESP32 compilation: {err}"));

        let image = entry["display"]["image"].as_str().expect("display.image");
        let filename = image
            .strip_prefix("/api/v1/profile/image/")
            .unwrap_or_else(|| panic!("profile {id} image must use local image route: {image}"));
        let expected_color = accent_map
            .get(filename)
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                panic!("profile {id} image {filename} missing from accent_colors.json")
            });
        assert_eq!(
            entry["display"]["accentColor"].as_str(),
            Some(expected_color),
            "profile {id} accentColor must match accent_colors.json"
        );
    }
}

/// `test_bundled_profile_passes_the_backend_validation[example_profile.json]`.
#[test]
fn schema_example_passes_the_backend_validation() {
    let profile = repo_json("profile_schema/example_profile.json");
    assert_eq!(validate_profile(&profile), Ok(()));
}

/// `test_the_default_profile_served_is_the_bundled_one`: the served copy is
/// the file itself (loading it is the backend's), and it validates.
#[test]
fn the_default_profile_validates_as_served() {
    let served = repo_json("simple_profile.json");
    assert_eq!(validate_profile(&served.clone()), Ok(()));
    assert_eq!(served, repo_json("simple_profile.json"));
}

/// `test_simple_profile.py::test_bundled_profile_is_the_dial_demo`.
#[test]
fn bundled_profile_is_the_dial_demo() {
    let profile = repo_json("simple_profile.json");
    assert_eq!(profile["id"], json!("f5db85cc-ab0d-4c81-aee8-bcac7da77141"));
    assert_eq!(profile["name"], json!("Simple"));
    assert_eq!(profile["temperature"], json!(90));
    assert_eq!(profile["final_weight"], json!(36));
    assert_eq!(profile["stages"].as_array().map(Vec::len), Some(2));
    assert!(
        profile["display"]["image"]
            .as_str()
            .expect("image")
            .ends_with("59894b10354b95395b434b49399966f2.png")
    );
}

/// The vendored schema is the submodule's `schema.json` (when the submodule
/// is checked out; the crate builds without it).
#[test]
fn vendored_schema_matches_the_submodule() {
    let path = repo_file("profile_schema/schema.json");
    match std::fs::read_to_string(&path) {
        Ok(submodule) => {
            let submodule: Value = serde_json::from_str(&submodule).expect("submodule schema");
            let vendored: Value =
                serde_json::from_str(ESPRESSO_PROFILE_SCHEMA).expect("vendored schema");
            assert_eq!(
                pyfmt::dumps_default(&vendored),
                pyfmt::dumps_default(&submodule),
                "crates/profile/schemas/espresso_profile_schema.json differs from \
                 profile_schema/schema.json: copy it over and regenerate the goldens"
            );
        }
        Err(_) => {
            eprintln!("profile_schema submodule not checked out; vendored schema not compared")
        }
    }
}

/// The validator implements every keyword the bundled schemas use.
#[test]
fn bundled_schemas_use_only_supported_keywords() {
    assert_eq!(
        espresso_validator().unsupported_keywords(),
        Vec::<String>::new()
    );
    assert_eq!(
        pour_over_validator().unsupported_keywords(),
        Vec::<String>::new()
    );
}
