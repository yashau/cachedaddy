//! `[log]` and `[[exporter]]`: the log level's forms, exporters' keys beside the core's, and
//! which access lines each exporter and stdout take.

use std::time::Duration;

use cachedaddy_api::HumanDuration;

use super::{MINIMAL, loaded, problems};
use crate::config::render;

#[test]
fn exporters_take_the_cores_queue_and_send_keys_beside_their_own() {
    let text = format!(
        "{MINIMAL}\n[[exporter]]\nname = \"collector\"\ntype = \"dummy\"\ntoken = \"t\"\nqueue_size = 64\nbatch_size = 8\nbatch_interval = \"2s\"\ntimeout = \"3s\"\nca_file = \"/etc/cachedaddy/ca.pem\"\n"
    );
    let config = loaded(&text, &[]).config;
    let exporter = &config.exporter[0];
    assert_eq!(exporter.name.as_str(), "collector");
    assert_eq!(exporter.export.queue_size, 64);
    assert_eq!(exporter.export.batch_size, 8);
    assert_eq!(
        exporter.export.batch_interval,
        HumanDuration(Duration::from_secs(2))
    );
    assert_eq!(
        exporter.export.timeout,
        HumanDuration(Duration::from_secs(3))
    );
    assert_eq!(
        exporter.export.ca_file.as_deref(),
        Some(std::path::Path::new("/etc/cachedaddy/ca.pem"))
    );
    // The core's keys are not the plugin's: the plugin sees only its token.
    assert_eq!(exporter.settings.len(), 1);
    // Defaults, printed by check-config.
    let defaults = loaded(&format!("{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\n"), &[]).config;
    assert_eq!(
        defaults.exporter[0].export,
        crate::config::Export::default()
    );
    let rendered = render(&defaults).unwrap();
    assert!(rendered.contains("queue_size = 2048"), "{rendered}");

    let found = problems(
        &format!(
            "{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\nqueue_size = 0\ntimeout = \"0ms\"\nca_file = \"ca.pem\"\n"
        ),
        &[],
    );
    for want in [
        "exporter.dummy.queue_size: must be at least 1",
        "exporter.dummy.timeout: must be longer than 0ms",
        "exporter.dummy.ca_file: must be an absolute path",
    ] {
        assert!(found.iter().any(|f| f == want), "no {want:?} in {found:#?}");
    }
}

#[test]
fn the_log_level_takes_the_modes_the_alias_and_directives() {
    for level in ["debug", "info", "warning", "warn", "error", "trace"] {
        let text = format!("{MINIMAL}\n[log]\nlevel = \"{level}\"\n");
        assert_eq!(loaded(&text, &[]).config.log.level, level);
    }
    let directives = format!("{MINIMAL}\n[log]\nlevel = \"warn,cachedaddy::access=info\"\n");
    assert_eq!(
        loaded(&directives, &[]).config.log.level,
        "warn,cachedaddy::access=info"
    );
    // The environment overrides it.
    let from_env = loaded(MINIMAL, &[("CACHEDADDY_LOG__LEVEL", "warning")]).config;
    assert_eq!(from_env.log.level, "warning");
    // A misspelt mode is refused, naming the key and the modes.
    let found = problems(&format!("{MINIMAL}\n[log]\nlevel = \"debgu\"\n"), &[]);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].starts_with("log.level: not a level: \"debgu\"") && found[0].contains("warning"),
        "{found:#?}"
    );
    let found = problems(MINIMAL, &[("CACHEDADDY_LOG__LEVEL", "loud")]);
    assert!(
        found
            .iter()
            .any(|f| f.starts_with("log.level: not a level")),
        "{found:#?}"
    );
}

#[test]
fn a_level_tracing_cannot_parse_safely_is_a_problem_not_a_panic() {
    // The `config` fuzz target's crash, as it was: a comment for the file and one override.
    let found = problems(
        "# Python package indexes on one znode.example.or",
        &[(
            "CACHEDADDY_LOG__LEVEL",
            "dLLLLLLLLLfilesystem blobs, tde rbeme reference is design.ECTIONS\u{feff}=10",
        )],
    );
    assert!(
        found
            .iter()
            .any(|f| f.starts_with("log.level: not a level") && f.contains("visible ASCII")),
        "{found:#?}"
    );
}

#[test]
fn exporters_choose_their_access_lines_and_stdout_its_own() {
    // By default: failed requests' lines only, every one of them; stdout gets all.
    let defaults = loaded(&format!("{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\n"), &[]).config;
    let export = &defaults.exporter[0].export;
    assert_eq!(
        export.access,
        cachedaddy_core::settings::AccessLines::Errors
    );
    assert!((export.access_sample - 1.0).abs() < f64::EPSILON);
    assert_eq!(export.access_slow, None);
    assert!(defaults.log.access);
    let rendered = render(&defaults).unwrap();
    assert!(rendered.contains("access = \"errors\""), "{rendered}");

    let text = format!(
        "{MINIMAL}\n[log]\naccess = false\n[[exporter]]\ntype = \"dummy\"\naccess = \"all\"\naccess_sample = 0.01\naccess_slow = \"10s\"\n"
    );
    let config = loaded(&text, &[]).config;
    let export = &config.exporter[0].export;
    assert_eq!(export.access, cachedaddy_core::settings::AccessLines::All);
    assert!((export.access_sample - 0.01).abs() < f64::EPSILON);
    assert_eq!(
        export.access_slow,
        Some(HumanDuration(Duration::from_secs(10)))
    );
    assert!(!config.log.access);
    // The core's keys, not the plugin's.
    assert_eq!(config.exporter[0].settings.len(), 0);

    let found = problems(
        &format!(
            "{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\naccess_sample = 1.5\naccess_slow = \"0ms\"\n"
        ),
        &[],
    );
    for want in [
        "exporter.dummy.access_sample: must be from 0.0 to 1.0",
        "exporter.dummy.access_slow: must be longer than 0ms",
    ] {
        assert!(found.iter().any(|f| f == want), "no {want:?} in {found:#?}");
    }
    let found = problems(
        &format!("{MINIMAL}\n[[exporter]]\ntype = \"dummy\"\naccess = \"some\"\n"),
        &[],
    );
    assert!(
        found.iter().any(|f| f.starts_with("exporter.dummy")),
        "{found:#?}"
    );
}

#[test]
fn the_log_overflow_drops_by_default_and_can_wait() {
    use crate::config::LogOverflow;
    let defaults = loaded(MINIMAL, &[]).config;
    assert_eq!(defaults.log.overflow, LogOverflow::Drop);
    // Printed by check-config.
    let rendered = render(&defaults).unwrap();
    assert!(rendered.contains("overflow = \"drop\""), "{rendered}");
    let wait = loaded(&format!("{MINIMAL}\n[log]\noverflow = \"wait\"\n"), &[]).config;
    assert_eq!(wait.log.overflow, LogOverflow::Wait);
    let from_env = loaded(MINIMAL, &[("CACHEDADDY_LOG__OVERFLOW", "wait")]).config;
    assert_eq!(from_env.log.overflow, LogOverflow::Wait);
    let found = problems(&format!("{MINIMAL}\n[log]\noverflow = \"block\"\n"), &[]);
    assert!(found.iter().any(|f| f.contains("block")), "{found:#?}");
}
