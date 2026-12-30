use runtime::workspace::Workspace;
use std::{fs, time::Duration};
use syzygy_local_tools::search::{self, GrepOptions, Hits, OutputMode};

#[test]
fn pages_report_actual_truncation_and_keep_paths_structured() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    fs::write(dir.path().join("one.txt"), "hit\nhit\n").unwrap();
    let glob = search::glob(&ws, "*.txt", None).unwrap();
    assert_eq!(glob.items, ["one.txt"]);
    assert_eq!(glob.cut, None);
    for limit in [1, 2] {
        let page = search::grep(
            &ws,
            &GrepOptions {
                pattern: "hit".into(),
                head_limit: Some(limit),
                output_mode: OutputMode::Content,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.cut, (limit == 1).then_some(1));
        let Hits::Lines(lines) = page.items else {
            panic!("expected content")
        };
        assert_eq!(lines.len(), limit);
        assert_eq!(lines[0].0.as_deref(), Some("one.txt"));
    }
}
#[test]
#[ignore = "deterministic local file and search performance probe"]
fn perf_probe_local_tools() {
    use std::{hint::black_box, time::Instant};
    use syzygy_local_tools::files::{self, Read};

    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let record = "needle: a short line with a match and more text to skip.\n";
    let name = "many.txt";
    fs::write(dir.path().join(name), record.repeat(100_000)).unwrap();
    let sample = |label: &str, run: &dyn Fn()| {
        run();
        let mut times = [Duration::ZERO; 9];
        for time in &mut times {
            let start = Instant::now();
            run();
            *time = start.elapsed();
        }
        times.sort();
        println!(
            "{label} 100000 lines median {:?} max {:?}",
            times[4], times[8]
        );
    };
    sample("grep-250", &|| {
        let result = search::grep(
            &ws,
            &GrepOptions {
                pattern: "needle".into(),
                output_mode: OutputMode::Content,
                path: Some(name.into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(black_box(result).cut, Some(search::HEAD_LIMIT));
    });
    sample("read-10", &|| {
        let read = files::read(&ws, name, Some(20), Some(10)).unwrap();
        assert!(matches!(black_box(read), Read::Text(s) if s.lines.len() == 10));
    });
}
