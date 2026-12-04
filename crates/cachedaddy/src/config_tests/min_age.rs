//! The minimum release age, from its section and each cache, and its checks.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::{MINIMAL, loaded, problems};
use crate::config::render;

#[test]
fn a_minimum_release_age_loads_from_the_section_and_each_cache() {
    let text = format!(
        "{MINIMAL}\n{}",
        r#"
        [min_age]
        age = "3d"
        mode = "report"

        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        min_age = { mode = "enforce", exempt = ["@myorg/*"], packages = { "left-pad" = "7d", fast = "0ms" } }

        [[cache]]
        name = "pypi"
        type = "dummy"
        hosts = ["pypi.example.org"]
        "#
    );
    let config = loaded(&text, &[]).config;
    assert_eq!(
        config.min_age.age,
        Some(HumanDuration(Duration::from_hours(72)))
    );
    let npm = config.cache[0].common.min_age.as_ref().unwrap();
    assert_eq!(npm.age, None);
    assert_eq!(npm.exempt, ["@myorg/*"]);
    assert_eq!(
        npm.packages["left-pad"],
        HumanDuration(Duration::from_hours(168))
    );
    assert_eq!(config.cache[1].common.min_age, None);
    // Printed as loaded, and read back the same.
    let rendered = render(&config).unwrap();
    assert!(rendered.contains("[min_age]"), "{rendered}");
    assert_eq!(render(&loaded(&rendered, &[]).config).unwrap(), rendered);
    // Left out, the section is not printed.
    assert!(
        !render(&loaded(MINIMAL, &[]).config)
            .unwrap()
            .contains("min_age")
    );
}

#[test]
fn minimum_release_age_settings_are_checked() {
    let unknown = format!(
        "{MINIMAL}\n{}",
        r#"
        [min_age]
        mode = "sometimes"

        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        min_age = { colour = "red" }
        "#
    );
    let found = problems(&unknown, &[]);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found.iter().any(|f| f.starts_with("min_age.mode")),
        "{found:?}"
    );
    assert!(found.iter().any(|f| f.contains("colour")), "{found:?}");
    let checked = format!(
        "{MINIMAL}\n{}",
        r#"
        [[cache]]
        name = "npm"
        type = "dummy"
        hosts = ["npm.example.org"]
        min_age = { exempt = [""], packages = { "@org/*" = "1d" } }
        "#
    );
    assert_eq!(
        problems(&checked, &[]),
        [
            "cache.npm.min_age.exempt[0]: must not be empty",
            "cache.npm.min_age.packages.@org/*: must name one package (patterns go in exempt)",
        ]
    );
}
