use super::*;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/merged manifest"
);

pub(crate) struct Fixture(pub PathBuf);

impl Fixture {
    pub(crate) fn new(name: &str) -> Self {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("droid lite manifest {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let fixture = Self(root);
        for path in [
            "settings.gradle",
            "build.gradle",
            "app/build.gradle",
            "feature/build.gradle",
            "app/src/main/AndroidManifest.xml",
            "app/src/release/AndroidManifest.xml",
            "feature/src/main/AndroidManifest.xml",
        ] {
            fixture.write(
                fixture.0.join(path),
                &fs::read_to_string(Path::new(FIXTURE).join(path)).unwrap(),
            );
        }
        fixture.write(
            fixture
                .0
                .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml"),
            include_str!("../tests/fixtures/merged manifest/aar/AndroidManifest.xml"),
        );
        for (module, variant) in [
            ("app", "debug"),
            ("app", "release"),
            ("feature", "debug"),
            ("feature", "release"),
        ] {
            let inputs = Path::new(FIXTURE).join(format!("outputs/{module}/{variant}"));
            let output = Build::new(&fixture.0.join(module), variant);
            fixture.write(
                output.xml,
                &fs::read_to_string(inputs.join("merged.xml")).unwrap(),
            );
            let report = fs::read_to_string(inputs.join("report.txt"))
                .unwrap()
                .replace(
                    "@FIXTURE@/aar",
                    "@FIXTURE@/.gradle/caches/transforms/fixture/transformed/library",
                )
                .replace("@FIXTURE@", fixture.0.to_str().unwrap());
            fixture.write(output.report, &report);
        }
        fixture
    }

    pub(crate) fn make_large(&self) {
        use std::fmt::Write as _;
        let module = self.0.join("app");
        let source = module.join("src/main/AndroidManifest.xml");
        let build = Build::new(&module, "debug");
        let mut xml = format!("<manifest xmlns:android=\"{ANDROID}\">\n");
        let mut report = format!(
            "-- Merging decision tree log ---\nmanifest\nADDED from {}:1:1\n",
            source.display()
        );
        for i in 0..1398 {
            writeln!(
                xml,
                "    <uses-permission android:name=\"example.permission.{i}\" />"
            )
            .unwrap();
            writeln!(report, "uses-permission#example.permission.{i}\nADDED from {}:{}:5\n\tandroid:name\n\t\tADDED from {}:{}:22", source.display(), i + 2, source.display(), i + 2).unwrap();
        }
        xml.push_str("</manifest>\n");
        fs::write(&source, &xml).unwrap();
        fs::write(&build.xml, &xml).unwrap();
        fs::write(&build.report, report).unwrap();
    }

    fn write(&self, path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn load(&self, variant: &str) -> Snapshot {
        Snapshot::load(&Project::open(&self.0), &self.0.join("app"), variant)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn contributors<'a>(doc: &'a Manifest, token: &str) -> &'a [Source] {
    let start = doc
        .xml
        .find(token)
        .unwrap_or_else(|| panic!("Missing {token}"));
    &doc.link_at(start).unwrap().sources
}

#[test]
fn merger_report_traces_shared_nodes_attributes_and_tools_decisions() {
    let fixture = Fixture::new("shared");
    let doc = fixture.load("debug").result.unwrap();
    let application = contributors(&doc, "<activity");
    assert_eq!(application.len(), 2);
    assert_eq!(application[0].kind, Kind::Own);
    assert_eq!(application[1].kind, Kind::Module);
    assert!(
        application[1]
            .path
            .ends_with("feature/src/main/AndroidManifest.xml")
    );
    let feature_attr = &contributors(&doc, "android:enabled")[0];
    assert_eq!(feature_attr.position, Some((3, 42)));
    assert!(
        feature_attr
            .path
            .ends_with("feature/src/main/AndroidManifest.xml")
    );
    assert_eq!(contributors(&doc, "android:label").len(), 1);
    assert_eq!(
        contributors(&doc, "android:label")[0].position,
        Some((3, 18))
    );
    assert!(!doc.xml.contains("allowBackup"));
    assert!(!doc.xml.contains("Removed"));
    assert!(!doc.xml.contains("tools:"));
    let injected = &contributors(&doc, "android:minSdkVersion")[0];
    assert_eq!(injected.kind, Kind::Generated);
    assert_eq!(injected.position, None);
    let library = &contributors(&doc, "<receiver")[0];
    assert_eq!(library.kind, Kind::Library);
    assert_eq!(library.position, Some((3, 9)));
    assert!(
        library
            .path
            .ends_with("transformed/library/AndroidManifest.xml")
    );
    assert!(
        library
            .path
            .to_string_lossy()
            .contains("droid lite manifest")
    );
}

#[test]
fn missing_and_stale_reports_require_a_build_and_variants_are_independent() {
    let fixture = Fixture::new("freshness");
    let debug = Build::new(&fixture.0.join("app"), "debug");
    assert!(
        !fixture
            .load("debug")
            .result
            .unwrap()
            .xml
            .contains("INTERNET")
    );
    assert!(
        fixture
            .load("release")
            .result
            .unwrap()
            .xml
            .contains("INTERNET")
    );

    let original = fs::read_to_string(&debug.report).unwrap();
    fs::remove_file(&debug.report).unwrap();
    assert_eq!(
        fixture.load("debug").result.err(),
        Some(Unavailable::Missing)
    );
    fs::write(&debug.report, original).unwrap();
    let release = Build::new(&fixture.0.join("app"), "release");
    let source = fixture.0.join("app/src/release/AndroidManifest.xml");
    let mtime = fs::metadata(source).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&release.report)
        .unwrap()
        .set_modified(mtime - std::time::Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        fixture.load("release").result.err(),
        Some(Unavailable::Stale)
    );
    assert!(fixture.load("debug").result.is_ok());

    let feature = Build::new(&fixture.0.join("feature"), "debug");
    let project = Project::open(&fixture.0);
    let fallback = feature.library_xml_candidates()[0].clone();
    fs::create_dir_all(fallback.parent().unwrap()).unwrap();
    fs::rename(&feature.xml, &fallback).unwrap();
    let feature_module = fixture.0.join("feature");
    assert!(
        Snapshot::load(&project, &feature_module, "debug")
            .result
            .is_ok()
    );
    fs::rename(fallback, feature.xml).unwrap();
    fs::remove_file(feature.report).unwrap();
    assert_eq!(
        fixture.load("debug").result.err(),
        Some(Unavailable::Missing)
    );
}

#[test]
fn loads_a_1400_line_merged_manifest_under_300_ms() {
    let fixture = Fixture::new("perf");
    fixture.make_large();
    let module = fixture.0.join("app");
    let project = Project::open(&fixture.0);
    let start = std::time::Instant::now();
    let doc = Snapshot::load(&project, &module, "debug").result.unwrap();
    let elapsed = start.elapsed();
    eprintln!("1,400-line manifest loaded in {elapsed:?}");
    assert_eq!(doc.xml.lines().count(), 1400);
    assert!(
        doc.link_at(doc.xml.rfind("example.permission.").unwrap())
            .is_some()
    );
    assert!(
        elapsed < std::time::Duration::from_millis(300),
        "{elapsed:?}"
    );
}

#[test]
fn an_aar_location_opens_the_manifest_entry() {
    use std::io::Write as _;
    let fixture = Fixture::new("archive");
    let archive = fixture.0.join(".gradle/caches/library with space.aar");
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    zip.start_file(NAME, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(include_bytes!(
        "../tests/fixtures/merged manifest/aar/AndroidManifest.xml"
    ))
    .unwrap();
    zip.finish().unwrap();

    let build = Build::new(&fixture.0.join("app"), "debug");
    let report = fs::read_to_string(&build.report).unwrap().replace(
        &fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml")
            .display()
            .to_string(),
        &archive.display().to_string(),
    );
    fs::write(build.report, report).unwrap();
    fs::File::options()
        .write(true)
        .open(build.xml)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    let doc = fixture.load("debug").result.unwrap();
    let source = &contributors(&doc, "<receiver")[0];
    assert_eq!(source.kind, Kind::Library);
    assert_eq!(source.position, Some((3, 9)));
    assert!(crate::libs::is_archive_path(&source.path));
    assert!(
        crate::libs::read_entry(&source.path)
            .unwrap()
            .contains(".LibraryReceiver")
    );
}
