use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use super::{filter, times};

/// Repodata as conda-build writes it, indented, with an undated record and one dated in seconds.
const REPODATA: &str = r#"{
  "info": {"subdir": "linux-64"},
  "packages": {
    "numpy-1.10.4-py27_0.tar.bz2": {"name": "numpy", "version": "1.10.4", "depends": ["python 2.7*"]},
    "numpy-1.26.0-py312_0.tar.bz2": {"name": "numpy", "timestamp": 1700000000, "md5": "x}\"{"}
  },
  "packages.conda": {
    "numpy-2.3.0-py312h_0.conda": {"name": "numpy", "timestamp": 1700000100000, "depends": []},
    "numpy-2.3.1-py312h_0.conda": {"name": "numpy", "timestamp": 1700000200000.0},
    "odd-name-1-0.conda": {"timestamp": "not a time"}
  },
  "removed": ["gone-1-0.tar.bz2"],
  "repodata_version": 1
}
"#;

fn at(ms: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
}

fn filtered(document: &str, held: &[&str]) -> std::io::Result<(String, usize)> {
    let held: HashSet<&str> = held.iter().copied().collect();
    let mut out = Vec::new();
    let dropped = filter(&mut document.as_bytes(), &mut out, &held)?;
    Ok((String::from_utf8(out).unwrap(), dropped))
}

#[test]
fn records_newer_than_the_cutoff_are_dated_and_undated_ones_are_not_listed() {
    let found = times(&mut REPODATA.as_bytes(), at(1_700_000_050_000)).unwrap();
    assert_eq!(
        found,
        [
            (
                "numpy-2.3.0-py312h_0.conda".to_owned(),
                at(1_700_000_100_000)
            ),
            (
                "numpy-2.3.1-py312h_0.conda".to_owned(),
                at(1_700_000_200_000)
            ),
        ]
    );
    // Seconds are read as seconds: before the cutoff, so not listed above; listed below.
    let all = times(&mut REPODATA.as_bytes(), SystemTime::UNIX_EPOCH).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(
        all[0],
        (
            "numpy-1.26.0-py312_0.tar.bz2".to_owned(),
            at(1_700_000_000_000)
        )
    );
}

#[test]
fn held_files_are_left_out_and_everything_else_is_kept() {
    let (nothing, dropped) = filtered(REPODATA, &[]).unwrap();
    assert_eq!(dropped, 0);
    let same: serde_json::Value = serde_json::from_str(&nothing).unwrap();
    assert_eq!(
        same,
        serde_json::from_str::<serde_json::Value>(REPODATA).unwrap()
    );
    let (text, dropped) = filtered(
        REPODATA,
        &[
            "numpy-1.26.0-py312_0.tar.bz2",
            "numpy-2.3.1-py312h_0.conda",
            "odd-name-1-0.conda",
        ],
    )
    .unwrap();
    assert_eq!(dropped, 3);
    let left: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut expected: serde_json::Value = serde_json::from_str(REPODATA).unwrap();
    let packages = expected["packages"].as_object_mut().unwrap();
    packages.remove("numpy-1.26.0-py312_0.tar.bz2");
    let conda = expected["packages.conda"].as_object_mut().unwrap();
    conda.remove("numpy-2.3.1-py312h_0.conda");
    conda.remove("odd-name-1-0.conda");
    assert_eq!(left, expected);
    // Every record of an object held: the object is left empty, and still JSON.
    let (text, _) = filtered(
        REPODATA,
        &[
            "numpy-1.10.4-py27_0.tar.bz2",
            "numpy-1.26.0-py312_0.tar.bz2",
        ],
    )
    .unwrap();
    let left: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(left["packages"], serde_json::json!({}));
    assert_eq!(left["repodata_version"], 1);
}

#[test]
fn the_first_record_held_leaves_no_stray_comma() {
    let document =
        r#"{"packages.conda":{"a-1-0.conda":{},"b-1-0.conda":{"x":[1,{"y":"]"}]}},"packages":{}}"#;
    let (text, dropped) = filtered(document, &["a-1-0.conda"]).unwrap();
    assert_eq!(dropped, 1);
    assert_eq!(
        text,
        r#"{"packages.conda":{"b-1-0.conda":{"x":[1,{"y":"]"}]}},"packages":{}}"#
    );
    let (text, _) = filtered("{}", &["a-1-0.conda"]).unwrap();
    assert_eq!(text, "{}");
}

#[test]
fn broken_documents_are_refused() {
    for broken in [
        "",
        "[]",
        r#"{"packages": {"a-1-0.conda": {"#,
        r#"{"packages": {"a-1-0.conda" {}}}"#,
        r#"{"packages": {"a-1-0.conda": {}},}"#,
        r#"{"packages": {"a-1-0.conda": ,}}"#,
        r#"{"packages": {}} {}"#,
        r#"{"info": {]]}"#,
        r#"{"info": "open"#,
    ] {
        assert!(filtered(broken, &["a-1-0.conda"]).is_err(), "{broken}");
        assert!(
            times(&mut broken.as_bytes(), SystemTime::UNIX_EPOCH).is_err(),
            "{broken}"
        );
    }
}
