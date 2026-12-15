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
            "nosrc/build.gradle",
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
        // Dependencies first: an app's merge is newer than the outputs it merged.
        for (module, variant) in [
            ("nosrc", "debug"),
            ("feature", "debug"),
            ("feature", "release"),
            ("app", "debug"),
            ("app", "release"),
        ] {
            let inputs = Path::new(FIXTURE).join(format!("outputs/{module}/{variant}"));
            let output = Build::new(&fixture.0.join(module), variant);
            // Libraries write process<Variant>Manifest, apps process<Variant>MainManifest.
            let xml = if module == "app" {
                output.xml.clone()
            } else {
                output.library_xml_candidates()[0].clone()
            };
            fixture.write(xml, &fs::read_to_string(inputs.join("merged.xml")).unwrap());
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

    /// Rewrites a module's report after the build, so it is newer than every source.
    pub(crate) fn edit_report(
        &self,
        module: &str,
        variant: &str,
        edit: impl FnOnce(String) -> String,
    ) {
        let build = Build::new(&self.0.join(module), variant);
        let text = edit(fs::read_to_string(&build.report).unwrap());
        fs::write(&build.report, text).unwrap();
        // The merged XML must stay at least as new as the sources the test adds. The report gets
        // the same time: the file system's write time can be a few microseconds before `now`.
        let xml = [build.xml.clone()]
            .into_iter()
            .chain(build.library_xml_candidates())
            .find(|xml| xml.exists())
            .unwrap();
        let now = SystemTime::now();
        for path in [xml, build.report] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(now)
                .unwrap();
        }
        if module != "app" {
            // The app merged this module's outputs after they were written.
            let app = Build::new(&self.0.join("app"), variant);
            for path in [app.xml, app.report] {
                if path.exists() {
                    fs::File::options()
                        .write(true)
                        .open(path)
                        .unwrap()
                        .set_modified(now + std::time::Duration::from_millis(5))
                        .unwrap();
                }
            }
        }
    }

    /// `count` decisions from distinct files, as a large app's report has.
    pub(crate) fn make_many_sources(&self, count: usize) {
        use std::fmt::Write as _;
        let build = Build::new(&self.0.join("app"), "debug");
        let mut xml = format!("<manifest xmlns:android=\"{ANDROID}\">\n");
        let mut report = String::from("-- Merging decision tree log ---\nmanifest\n");
        for i in 0..count {
            let source = self.0.join(format!("lib{i}/src/main/AndroidManifest.xml"));
            self.write(source.clone(), "<manifest />\n");
            writeln!(
                xml,
                "    <uses-permission android:name=\"example.permission.{i}\" />"
            )
            .unwrap();
            writeln!(
                report,
                "uses-permission#example.permission.{i}\nADDED from [lib{i}:1.0] {}:1:5",
                source.display()
            )
            .unwrap();
        }
        xml.push_str("</manifest>\n");
        fs::write(&build.xml, xml).unwrap();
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
    let library = feature.library_xml_candidates();
    let fallback = library[1].clone();
    fs::rename(&library[0], &fallback).unwrap();
    let feature_module = fixture.0.join("feature");
    assert!(
        Snapshot::load(&project, &feature_module, "debug")
            .result
            .is_ok()
    );
    fs::rename(fallback, &library[0]).unwrap();
    // A dependency whose report is gone only loses its own links.
    fs::remove_file(feature.report).unwrap();
    let doc = fixture.load("debug").result.expect("the app view stays");
    assert_eq!(contributors(&doc, "<activity").len(), 1);
    assert_eq!(contributors(&doc, "<activity")[0].kind, Kind::Own);
}

#[test]
fn loads_a_1400_line_merged_manifest_quickly() {
    let fixture = Fixture::new("perf");
    fixture.make_large();
    let module = fixture.0.join("app");
    let project = Project::open(&fixture.0);
    let start = std::time::Instant::now();
    let doc = Snapshot::load(&project, &module, "debug").result.unwrap();
    let elapsed = start.elapsed();
    eprintln!("1,400-line manifest loaded in {elapsed:?}");
    assert_eq!(doc.xml.lines().count(), 1400);
    let last = doc
        .link_at(doc.xml.rfind("example.permission.").unwrap())
        .unwrap();
    assert_eq!(last.sources.len(), 1);
    assert_eq!(
        last.sources[0].path.as_ref(),
        fixture.0.join("app/src/main/AndroidManifest.xml")
    );
    assert_eq!(last.sources[0].position, Some((1399, 22)));
    // Generous on purpose: a loaded CI machine must not fail this. The time is logged above.
    assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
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

fn only<'a>(doc: &'a Manifest, token: &str) -> &'a Source {
    let sources = contributors(doc, token);
    assert_eq!(sources.len(), 1, "{sources:?}");
    &sources[0]
}

#[test]
fn a_deleted_build_temp_manifest_is_generated_and_never_stale() {
    let fixture = Fixture::new("nosrc");
    let temp = fixture.0.join(
        "nosrc/build/intermediates/tmp/ProcessLibraryManifest/debug/tempAndroidManifest123.xml",
    );
    assert!(!temp.exists());
    assert!(!fixture.0.join("nosrc/src").exists());
    let doc = fixture
        .load("debug")
        .result
        .expect("a missing AGP temp file must not make the whole view stale");
    let token = "<uses-permission android:name=\"example.permission.NOSRC";
    let source = only(&doc, token);
    assert_eq!(source.kind, Kind::Generated);
    assert_eq!(source.position, None);
    // The rest of the view still links to real sources.
    assert_eq!(contributors(&doc, "<activity")[0].kind, Kind::Own);
    // No temp file is listed as a source either.
    assert!(
        doc.sources
            .iter()
            .all(|s| !s.path.starts_with(fixture.0.join("nosrc")))
    );
}

#[test]
fn a_build_folder_path_that_is_not_a_merged_manifest_is_generated() {
    let fixture = Fixture::new("packaged");
    let packaged = fixture
        .0
        .join("feature/build/intermediates/packaged_manifests/debug/AndroidManifest.xml");
    let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
    fixture.edit_report("feature", "debug", |text| {
        text.replace(
            &format!("{}:3:9-67", src.display()),
            &format!("{}:3:9-67", packaged.display()),
        )
    });
    fs::create_dir_all(packaged.parent().unwrap()).unwrap();
    fs::write(&packaged, "<manifest/>").unwrap();
    let doc = fixture.load("debug").result.unwrap();
    let sources = contributors(&doc, "<activity");
    assert_eq!(sources.last().unwrap().kind, Kind::Generated);
    assert_eq!(sources.last().unwrap().position, None);
}

#[test]
fn a_source_from_another_checkout_is_remapped_by_its_module_suffix() {
    let fixture = Fixture::new("foreign");
    let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
    let foreign = "/Users/someone/OtherCheckout-wt-1/feature/src/main/AndroidManifest.xml";
    fixture.edit_report("feature", "debug", |text| {
        text.replace(&src.display().to_string(), foreign)
    });
    let doc = fixture.load("debug").result.unwrap();
    let source = &contributors(&doc, "<activity")[1];
    assert_eq!(source.path.as_ref(), src);
    assert_eq!(source.kind, Kind::Module);
    assert!(!source.outside);
    // Staleness follows the remapped file in this project.
    let report = Build::new(&fixture.0.join("feature"), "debug").report;
    let before = fs::metadata(&report).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&src)
        .unwrap()
        .set_modified(before + std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!(fixture.load("debug").result.err(), Some(Unavailable::Stale));
}

#[test]
fn a_source_with_no_counterpart_here_is_outside_and_never_stale() {
    let fixture = Fixture::new("outside");
    let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
    let foreign = "/Users/someone/OtherCheckout/zzz/src/main/AndroidManifest.xml";
    fixture.edit_report("feature", "debug", |text| {
        text.replace(&src.display().to_string(), foreign)
    });
    let doc = fixture.load("debug").result.unwrap();
    let source = &contributors(&doc, "<activity")[1];
    assert_eq!(source.path.to_str(), Some(foreign));
    assert!(source.outside);
    assert!(source.position.is_some());
}

#[test]
fn a_missing_gradle_cache_library_keeps_its_link_and_the_view_loads() {
    let fixture = Fixture::new("nolibrary");
    fs::remove_dir_all(
        fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library"),
    )
    .unwrap();
    let doc = fixture
        .load("debug")
        .result
        .expect("a deleted cache folder must not stale the view");
    let source = &contributors(&doc, "<receiver")[0];
    assert_eq!(source.kind, Kind::Library);
    assert_eq!(source.position, Some((3, 9)));
    assert!(!source.path.exists());
}

#[test]
fn a_missing_module_source_is_still_stale() {
    let fixture = Fixture::new("gone");
    fs::remove_file(fixture.0.join("feature/src/main/AndroidManifest.xml")).unwrap();
    assert_eq!(fixture.load("debug").result.err(), Some(Unavailable::Stale));
}

#[test]
fn an_attribution_is_matched_by_its_tag() {
    let fixture = Fixture::new("attribution");
    let doc = fixture.load("debug").result.unwrap();
    let source = only(&doc, "<attribution");
    assert_eq!(source.kind, Kind::Own);
    assert_eq!(source.position, Some((8, 5)));
    assert_eq!(only(&doc, "android:tag").position, Some((8, 18)));
}

#[test]
fn manifest_sources_skip_rejected_and_implied_decisions() {
    let fixture = Fixture::new("rejected");
    let rejected = fixture.0.join("rejected/src/main/AndroidManifest.xml");
    fs::create_dir_all(rejected.parent().unwrap()).unwrap();
    fs::write(&rejected, "<manifest/>").unwrap();
    fixture.edit_report("app", "debug", |text| {
        text.replace(
            "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\nIMPLIED from ",
            &format!(
                "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\nREJECTED from [:rejected] {}:1:1\nIMPLIED from ",
                rejected.display()
            ),
        )
    });
    let doc = fixture.load("debug").result.unwrap();
    assert!(doc.sources.iter().any(|s| s.kind == Kind::Own));
    assert!(
        doc.sources
            .iter()
            .all(|s| !s.path.starts_with(fixture.0.join("rejected"))),
        "{:?}",
        doc.sources
    );
    // IMPLIED adds no contributor to the node it describes.
    assert!(contributors(&doc, "android.permission.WRITE_EXTERNAL_STORAGE").is_empty());
}

#[test]
fn crlf_in_every_input_keeps_exact_links_and_rows_without_a_carriage_return() {
    let fixture = Fixture::new("crlf");
    let crlf = |path: PathBuf| {
        let text = fs::read_to_string(&path).unwrap().replace('\n', "\r\n");
        fs::write(path, text).unwrap();
    };
    // Sources first, so every output stays newer than the sources.
    crlf(fixture.0.join("app/src/main/AndroidManifest.xml"));
    crlf(fixture.0.join("feature/src/main/AndroidManifest.xml"));
    crlf(
        fixture
            .0
            .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml"),
    );
    // Dependencies first, so every merge stays newer than what it merged.
    for module in ["nosrc", "feature", "app"] {
        let build = Build::new(&fixture.0.join(module), "debug");
        crlf(build.report.clone());
        crlf(if module == "app" {
            build.xml
        } else {
            build.library_xml_candidates()[0].clone()
        });
    }
    let doc = fixture.load("debug").result.unwrap();
    for row in 0..doc.line_count() {
        assert!(!doc.xml[doc.line_range(row)].ends_with('\r'), "row {row}");
    }
    assert!(doc.xml.contains("\r\n"));
    let activity = contributors(&doc, "<activity");
    assert_eq!(activity[0].position, Some((5, 9)));
    assert_eq!(activity[1].position, Some((3, 9)));
    assert!(
        activity[1]
            .path
            .ends_with("feature/src/main/AndroidManifest.xml")
    );
    let enabled = &contributors(&doc, "android:enabled")[0];
    assert_eq!(enabled.position, Some((3, 42)));
    // A node the merger only IMPLIED has no contributor, and a REJECTED one is not listed.
    assert!(contributors(&doc, "android.permission.WRITE_EXTERNAL_STORAGE").is_empty());
    assert_eq!(only(&doc, "android:label").position, Some((3, 18)));
}

#[test]
fn a_restored_checkout_follows_the_local_feature_artifacts() {
    let fixture = Fixture::new("restored");
    let root = fixture.0.display().to_string();
    let old = "/Users/someone/OldCheckout";
    // Both reports were restored wholesale: their own manifests prove the old prefix.
    fixture.edit_report("feature", "debug", |t| t.replace(&root, old));
    fixture.edit_report("app", "debug", |t| t.replace(&root, old));
    assert!(!Path::new(old).exists());
    let doc = fixture
        .load("debug")
        .result
        .expect("the dependency's outputs are read from this checkout");
    let enabled = &contributors(&doc, "android:enabled")[0];
    assert_eq!(enabled.position, Some((3, 42)));
    assert_eq!(
        enabled.path.as_ref(),
        fixture.0.join("feature/src/main/AndroidManifest.xml")
    );
    fs::remove_file(fixture.0.join("feature/src/main/AndroidManifest.xml")).unwrap();
    assert_eq!(fixture.load("debug").result.err(), Some(Unavailable::Stale));
}

#[test]
fn a_flavored_variant_finds_its_dash_named_report() {
    let fixture = Fixture::new("flavor");
    for module in ["nosrc", "feature", "app"] {
        let dir = fixture.0.join(module);
        let debug = Build::new(&dir, "debug");
        let free = Build::new(&dir, "freeDebug");
        let xml_of = |build: &Build| {
            if module == "app" {
                build.xml.clone()
            } else {
                build.library_xml_candidates()[0].clone()
            }
        };
        fixture.write(xml_of(&free), &fs::read_to_string(xml_of(&debug)).unwrap());
        let report = fs::read_to_string(&debug.report).unwrap().replace(
            "merged_manifest/debug/processDebugManifest",
            "merged_manifest/freeDebug/processFreeDebugManifest",
        );
        let dashed = dir.join("build/outputs/logs/manifest-merger-free-debug-report.txt");
        fixture.write(dashed, &report);
    }
    let doc = fixture
        .load("freeDebug")
        .result
        .expect("AGP writes free-debug, the task directory says freeDebug");
    assert_eq!(contributors(&doc, "<activity")[1].position, Some((3, 9)));
}

#[test]
fn uses_sdk_library_is_keyed_by_its_name_only() {
    let fixture = Fixture::new("sdklib");
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/AndroidManifest.xml");
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    </application>\n",
        "        <uses-sdk-library android:name=\"com.example.sdk\" android:versionMajor=\"1\" />\n    </application>\n",
    );
    fs::write(&build.xml, xml).unwrap();
    fixture.edit_report("app", "debug", |t| {
        format!(
            "{t}uses-sdk-library#com.example.sdk\nADDED from {0}:6:9-80\n\tandroid:name\n\t\tADDED from {0}:6:28-52\n",
            src.display()
        )
    });
    let doc = fixture.load("debug").result.unwrap();
    let element = only(&doc, "<uses-sdk-library");
    assert_eq!(element.position, Some((6, 9)));
    assert_eq!(
        only(&doc, "android:name=\"com.example.sdk").position,
        Some((6, 28))
    );
}

/// `count` modules, each merged from the next one's report.
fn chain(root: &Path, count: usize, close_the_loop: bool) -> Project {
    let mut settings = String::new();
    for i in 0..count {
        settings += &format!("include ':m{i}'\n");
        let dir = root.join(format!("m{i}"));
        fs::create_dir_all(dir.join("src/main")).unwrap();
        fs::write(dir.join("build.gradle"), "").unwrap();
        fs::write(dir.join("src/main/AndroidManifest.xml"), "<manifest/>\n").unwrap();
    }
    fs::write(root.join("settings.gradle"), settings).unwrap();
    // Dependencies first: each merge is newer than the outputs it merged.
    for i in (0..count).rev() {
        let dir = root.join(format!("m{i}"));
        let build = Build::new(&dir, "debug");
        let xml = if i == 0 {
            build.xml.clone()
        } else {
            build.library_xml_candidates()[0].clone()
        };
        fs::create_dir_all(xml.parent().unwrap()).unwrap();
        fs::write(&xml, "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n</manifest>\n").unwrap();
        let next = if i + 1 < count {
            Some(i + 1)
        } else {
            close_the_loop.then_some(0)
        };
        let mut report = format!(
            "-- Merging decision tree log ---\nmanifest\nADDED from {}/src/main/AndroidManifest.xml:1:1-2:12\n",
            dir.display()
        );
        if let Some(next) = next {
            // The loop closes through an alias of the first module's merged manifest.
            let target = Build::new(&root.join(format!("m{next}")), "debug");
            let alias = if next == 0 {
                root.join("m1/../m0/build/intermediates/merged_manifest/debug/processDebugMainManifest/AndroidManifest.xml")
            } else {
                target.library_xml_candidates()[0].clone()
            };
            report += &format!("MERGED from [:m{next}] {}:1:1-2:12\n", alias.display());
        }
        fs::create_dir_all(build.report.parent().unwrap()).unwrap();
        fs::write(build.report, report).unwrap();
    }
    Project::open(root)
}

#[test]
fn a_very_deep_report_chain_ends_in_an_error_not_a_stack_overflow() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("droid lite deep {}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let project = chain(&root, 400, false);
    let result = Snapshot::load(&project, &root.join("m0"), "debug").result;
    let _ = fs::remove_dir_all(&root);
    assert_eq!(result.err(), Some(Unavailable::Invalid));
}

#[test]
fn a_report_loop_through_an_alias_path_ends() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("droid lite loop {}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let project = chain(&root, 4, true);
    let result = Snapshot::load(&project, &root.join("m0"), "debug").result;
    let _ = fs::remove_dir_all(&root);
    assert!(result.is_ok(), "{:?}", result.err());
}

/// One-off measurement on a real AGP build. Run with
/// `REAL_APP_ROOT=<project> cargo test real_app -- --ignored --nocapture`.
#[test]
#[ignore]
fn real_app_loads_and_reports_its_time() {
    let root = std::env::var_os("REAL_APP_ROOT")
        .map(PathBuf::from)
        .expect("set REAL_APP_ROOT to a built project to run this test");
    let project = Project::open(&root);
    let start = std::time::Instant::now();
    let snapshot = Snapshot::load(&project, &root.join("app"), "debug");
    let elapsed = start.elapsed();
    let check = std::time::Instant::now();
    let changed = inputs_changed(&snapshot.watch());
    eprintln!(
        "real app: load {elapsed:?}, changed() {:?} (changed={changed}), inputs {}",
        check.elapsed(),
        snapshot.inputs.len()
    );
    let doc = snapshot
        .result
        .as_ref()
        .unwrap_or_else(|reason| panic!("the real app did not load: {reason:?}"));
    eprintln!(
        "ok: {} lines, {} spans, {} sources, {} spans with a contributor",
        doc.line_count(),
        doc.spans.len(),
        doc.sources.len(),
        doc.spans
            .iter()
            .filter(|span| !span.sources.is_empty())
            .count()
    );
    let mut bare: std::collections::BTreeMap<String, usize> = Default::default();
    for span in doc.spans.iter().filter(|span| span.sources.is_empty()) {
        let text = &doc.xml[span.range.clone()];
        *bare.entry(text.chars().take(24).collect()).or_default() += 1;
    }
    let mut bare: Vec<_> = bare.into_iter().collect();
    bare.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    eprintln!(
        "spans without a contributor, top: {:?}",
        &bare[..bare.len().min(12)]
    );
    let (elements, attributes) = assert_exact_links(doc);
    assert!(
        elements > 100,
        "only {elements} element links could be checked"
    );
    assert!(
        attributes > 100,
        "only {attributes} attribute links could be checked"
    );
    eprintln!("{elements} element and {attributes} attribute links point at their own source");
    assert!(
        doc.sources
            .iter()
            .any(|s| s.kind == Kind::Own && s.path.ends_with("app/src/main/AndroidManifest.xml")),
        "the app's own manifest contributes"
    );
    assert!(
        doc.sources.iter().any(|s| s.kind == Kind::Module),
        "a feature module contributes"
    );
    assert!(
        doc.sources.iter().any(|s| s.kind == Kind::Library),
        "a library contributes"
    );
}

/// Checks that every link into a local source stands at its own source, and returns how many
/// element and attribute links were checked. An element link must land on an element with the
/// same tag, `android:name` (a leading-dot or bare class name gains the package) and parent tag,
/// whose own attributes the merged element has. Each attribute is checked on its own, whatever
/// its element's links: the same attribute name, on such an element, and the merged value (or a
/// `${placeholder}`, or the class name the package expands) in at least one local source.
fn assert_exact_links(doc: &Manifest) -> (usize, usize) {
    type Pos = (usize, usize);
    struct Element {
        tag: String,
        name: Option<String>,
        parent: Option<String>,
        /// Where the parent element starts.
        parent_at: Option<Pos>,
        attrs: Vec<(String, String)>,
        /// Other elements of the file with the same tag, name and parent tag.
        twins: usize,
    }
    struct Index {
        elements: HashMap<Pos, Element>,
        /// Attribute name and value, and where its element starts.
        attrs: HashMap<Pos, (String, String, Pos)>,
    }
    fn canonical(a: &roxmltree::Attribute) -> String {
        match a.namespace() {
            Some(ANDROID) => format!("android:{}", a.name()),
            Some(TOOLS) => format!("tools:{}", a.name()),
            _ => a.name().to_string(),
        }
    }
    fn index(path: &Path) -> Option<Index> {
        let text = fs::read_to_string(path).ok()?;
        let sdoc = roxmltree::Document::parse(&text).ok()?;
        let pos = |at: usize| {
            let p = sdoc.text_pos_at(at);
            (p.row as usize, p.col as usize)
        };
        let mut elements = HashMap::new();
        let mut attrs = HashMap::new();
        let key = |n: roxmltree::Node| {
            (
                n.tag_name().name().to_string(),
                n.attribute((ANDROID, "name")).map(str::to_owned),
                n.parent_element().map(|p| p.tag_name().name().to_string()),
            )
        };
        let mut keys: HashMap<_, usize> = HashMap::new();
        for n in sdoc.descendants().filter(roxmltree::Node::is_element) {
            *keys.entry(key(n)).or_default() += 1;
        }
        for n in sdoc.descendants().filter(roxmltree::Node::is_element) {
            let at = pos(n.range().start);
            let (tag, name, parent) = key(n);
            let twins = keys[&(tag.clone(), name.clone(), parent.clone())] - 1;
            elements.insert(
                at,
                Element {
                    tag,
                    name,
                    parent,
                    parent_at: n.parent_element().map(|p| pos(p.range().start)),
                    attrs: n
                        .attributes()
                        .map(|a| (canonical(&a), a.value().to_string()))
                        .collect(),
                    twins,
                },
            );
            for a in n.attributes() {
                attrs.insert(
                    pos(a.range().start),
                    (canonical(&a), a.value().to_string(), at),
                );
            }
        }
        Some(Index { elements, attrs })
    }
    fn value_matches(source: &str, merged: &str) -> bool {
        source == merged
            || source.contains("${")
            || ((source.starts_with('.') || !source.contains('.'))
                && merged.ends_with(&format!(".{}", source.trim_start_matches('.'))))
    }
    fn local(sources: &[Source]) -> Vec<(PathBuf, Pos)> {
        sources
            .iter()
            .filter(|s| !s.outside && matches!(s.kind, Kind::Own | Kind::Module))
            .filter_map(|s| {
                let (l, c) = s.position?;
                Some((s.path.to_path_buf(), (l as usize, c as usize)))
            })
            .collect()
    }
    let mut indexed: HashMap<PathBuf, Option<Index>> = HashMap::new();
    let merged = roxmltree::Document::parse(&doc.xml).unwrap();
    let (mut elements, mut attributes) = (0, 0);
    for node in merged.descendants().filter(roxmltree::Node::is_element) {
        let tag = node.tag_name().name();
        let name = node.attribute((ANDROID, "name"));
        let parent = node.parent_element().map(|p| p.tag_name().name());
        let merged_attrs: HashMap<String, &str> = node
            .attributes()
            .map(|a| (canonical(&a), a.value()))
            .collect();
        // The element a link lands on is this one: same tag, name and parent tag.
        let same_element = |e: &Element| {
            e.tag == tag
                && e.parent.as_deref() == parent
                && match (&e.name, name) {
                    (Some(n), Some(m)) => value_matches(n, m),
                    (n, m) => n.as_deref() == m,
                }
        };
        let links_of = |at: usize| {
            doc.link_at(at)
                .map(|span| local(&span.sources))
                .unwrap_or_default()
        };
        let element_links = links_of(node.range().start);
        let parent_links = node
            .parent_element()
            .map(|p| links_of(p.range().start))
            .unwrap_or_default();
        for (path, at) in &element_links {
            let Some(file) = indexed
                .entry(path.clone())
                .or_insert_with(|| index(path))
                .as_ref()
            else {
                continue;
            };
            let found = file.elements.get(at);
            // The element: same tag, name and parent tag; when the file has others like it
            // (`<data>` siblings), every attribute it has is in the merged one with its value
            // (a single one may have lost attributes to `tools:replace` / `tools:remove`).
            // Its parent: the one the merged parent links to in that file, when it links there.
            let parent_ok = |e: &Element| {
                let in_file: Vec<&Pos> = parent_links
                    .iter()
                    .filter(|(p, _)| p == path)
                    .map(|(_, at)| at)
                    .collect();
                in_file.is_empty() || e.parent_at.is_some_and(|p| in_file.contains(&&p))
            };
            assert!(
                found.is_some_and(|e| same_element(e)
                    && parent_ok(e)
                    && (e.twins == 0
                        || e.attrs.iter().all(|(n, v)| n.starts_with("tools:")
                            || n == "package"
                            || merged_attrs.get(n).is_some_and(|m| value_matches(v, m))))),
                "<{tag}> ({name:?}) -> {}:{}:{}",
                path.display(),
                at.0,
                at.1
            );
            elements += 1;
        }
        for a in node.attributes() {
            let attr = canonical(&a);
            let links = doc
                .link_at(a.range().start)
                .map(|span| local(&span.sources))
                .unwrap_or_default();
            let mut value_seen = links.is_empty();
            for (path, at) in links {
                let Some(file) = indexed
                    .entry(path.clone())
                    .or_insert_with(|| index(&path))
                    .as_ref()
                else {
                    value_seen = true;
                    continue;
                };
                let found = file.attrs.get(&at);
                let owner = found.and_then(|(_, _, owner)| file.elements.get(owner));
                // its element is the one the merged element links to in that file, if any
                let element_ok = found.is_some_and(|(_, _, owner)| {
                    let in_file: Vec<&Pos> = element_links
                        .iter()
                        .filter(|(p, _)| *p == path)
                        .map(|(_, at)| at)
                        .collect();
                    in_file.is_empty() || in_file.contains(&owner)
                });
                assert!(
                    found.is_some_and(|(n, _, _)| *n == attr)
                        && owner.is_some_and(same_element)
                        && element_ok,
                    "{attr} of <{tag} {name:?}> -> {}:{}:{}",
                    path.display(),
                    at.0,
                    at.1
                );
                value_seen |= found.is_some_and(|(_, v, _)| value_matches(v, a.value()));
                attributes += 1;
            }
            assert!(
                value_seen,
                "{attr}=\"{}\" of <{tag} {name:?}> links to no source with its value",
                a.value()
            );
        }
    }
    (elements, attributes)
}

pub(crate) fn report_of(fixture: &Fixture, module: &str, variant: &str) -> PathBuf {
    Build::new(&fixture.0.join(module), variant).report
}

#[test]
fn a_rebuilt_dependency_makes_the_app_snapshot_stale() {
    let fixture = Fixture::new("rebuilt");
    assert!(fixture.load("debug").result.is_ok());
    // Only the feature is rebuilt: its outputs are newer than the app's merge of them.
    let feature = Build::new(&fixture.0.join("feature"), "debug");
    let later = SystemTime::now() + std::time::Duration::from_secs(30);
    for path in [
        feature.report.clone(),
        feature.library_xml_candidates()[0].clone(),
    ] {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(later)
            .unwrap();
    }
    assert_eq!(fixture.load("debug").result.err(), Some(Unavailable::Stale));
}

#[test]
fn a_rejected_record_with_no_dependency_report_keeps_the_view() {
    let fixture = Fixture::new("rejected missing");
    let gone = fixture.0.join(
        "gone/build/intermediates/merged_manifest/debug/processDebugManifest/AndroidManifest.xml",
    );
    fixture.edit_report("app", "debug", |t| {
        t.replace(
            "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\n",
            &format!(
                "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\nREJECTED from [:gone] {}:5:5-60\n",
                gone.display()
            ),
        )
    });
    let doc = fixture
        .load("debug")
        .result
        .expect("a REJECTED record is no input");
    assert_eq!(contributors(&doc, "<activity")[0].kind, Kind::Own);
}

#[test]
fn a_root_module_report_from_another_checkout_is_remapped() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("droid lite rootmod {}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src/main")).unwrap();
    fs::write(
        root.join("build.gradle"),
        "plugins { id 'com.android.application' }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main/AndroidManifest.xml"),
        "<manifest>\n</manifest>\n",
    )
    .unwrap();
    let build = Build::new(&root, "debug");
    fs::create_dir_all(build.xml.parent().unwrap()).unwrap();
    fs::create_dir_all(build.report.parent().unwrap()).unwrap();
    fs::write(&build.xml, "<manifest>\n</manifest>\n").unwrap();
    fs::write(
        &build.report,
        "-- Merging decision tree log ---\nmanifest\nADDED from /Users/someone/OldCheckout/MyApp/src/main/AndroidManifest.xml:1:1-2:12\n",
    )
    .unwrap();
    let project = Project::open(&root);
    let doc = Snapshot::load(&project, &root, "debug").result;
    let doc = doc.unwrap_or_else(|reason| panic!("{reason:?}"));
    let source = &contributors(&doc, "<manifest")[0];
    let _ = fs::remove_dir_all(&root);
    assert_eq!(
        source.path.as_ref(),
        root.join("src/main/AndroidManifest.xml")
    );
    assert!(!source.outside);
}

#[test]
fn a_report_key_containing_from_is_not_a_decision() {
    let fixture = Fixture::new("from key");
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/AndroidManifest.xml");
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    </application>\n",
        "        <meta-data android:name=\"learn from home\" android:value=\"1\" />\n    </application>\n",
    );
    fs::write(&build.xml, xml).unwrap();
    fixture.edit_report("app", "debug", |t| {
        format!(
            "{t}meta-data#learn from home\nADDED from {0}:6:9-70\n\tandroid:name\n\t\tADDED from {0}:6:25-50\n",
            src.display()
        )
    });
    let doc = fixture.load("debug").result.unwrap();
    let element = only(&doc, "<meta-data");
    assert_eq!(element.position, Some((6, 9)));
    // The earlier node keeps only its own decisions.
    assert_eq!(contributors(&doc, "<attribution").len(), 1);
}

#[test]
fn a_cancelled_load_stops() {
    let fixture = Fixture::new("cancel");
    let cancel = std::sync::atomic::AtomicBool::new(true);
    let project = Project::open(&fixture.0);
    let snapshot = Snapshot::load_unless(&project, &fixture.0.join("app"), "debug", &cancel);
    assert!(snapshot.watch().len() < 3, "no module was read");
    assert_eq!(snapshot.result.err(), Some(Unavailable::Invalid));
}

#[test]
fn a_rejected_record_never_loads_its_dependency() {
    let fixture = Fixture::new("rejected stale");
    // The feature's release outputs are older than its sources: loading them says Stale.
    let release = Build::new(&fixture.0.join("feature"), "release");
    fs::File::options()
        .write(true)
        .open(&release.report)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(3600))
        .unwrap();
    let rejected = release.library_xml_candidates()[0].clone();
    fixture.edit_report("app", "debug", |t| {
        t.replace(
            "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\n",
            &format!(
                "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\nREJECTED from [:feature] {}:5:5-60\n",
                rejected.display()
            ),
        )
    });
    let doc = fixture
        .load("debug")
        .result
        .expect("a REJECTED record is not followed, so its Stale outputs do not matter");
    assert_eq!(contributors(&doc, "<activity")[0].kind, Kind::Own);
}

#[test]
fn a_feature_flagged_element_is_keyed_by_its_flag() {
    let fixture = Fixture::new("flagged");
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/AndroidManifest.xml");
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    </application>\n",
        "    </application>\n    <uses-permission android:name=\"example.permission.F\" />\n    <uses-permission android:name=\"example.permission.F\" android:featureFlag=\"flag\" />\n    <uses-permission android:name=\"example.permission.F\" android:featureFlag=\"!flag\" />\n",
    );
    fs::write(&build.xml, xml).unwrap();
    fixture.edit_report("app", "debug", |t| {
        let s = src.display();
        format!(
            "{t}uses-permission#example.permission.F\nADDED from {s}:6:5-60\nuses-permission#example.permission.F#flag\nADDED from {s}:7:5-60\nuses-permission#example.permission.F#!flag\nADDED from {s}:8:5-60\n"
        )
    });
    let doc = fixture.load("debug").result.unwrap();
    let position = |token: &str| {
        let at = doc.xml.find(token).unwrap();
        let sources = &doc.link_at(at).unwrap().sources;
        assert_eq!(sources.len(), 1, "{token}");
        sources[0].position
    };
    assert_eq!(
        position("<uses-permission android:name=\"example.permission.F\" />"),
        Some((6, 5))
    );
    assert_eq!(
        position(
            "<uses-permission android:name=\"example.permission.F\" android:featureFlag=\"flag\""
        ),
        Some((7, 5))
    );
    assert_eq!(
        position(
            "<uses-permission android:name=\"example.permission.F\" android:featureFlag=\"!flag\""
        ),
        Some((8, 5))
    );
}

#[test]
fn a_rejected_cache_record_does_not_make_the_view_stale() {
    let fixture = Fixture::new("rejected cache");
    let cache = fixture
        .0
        .join(".gradle/caches/transforms/fixture/transformed/other/AndroidManifest.xml");
    fixture.write(cache.clone(), "<manifest />\n");
    fixture.edit_report("app", "debug", |t| {
        t.replace(
            "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\n",
            &format!(
                "uses-permission#android.permission.WRITE_EXTERNAL_STORAGE\nREJECTED from [other:lib:1.0] {}:1:1-10\n",
                cache.display()
            ),
        )
    });
    // The file was restored after the app merged.
    fs::File::options()
        .write(true)
        .open(&cache)
        .unwrap()
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();
    let doc = fixture
        .load("debug")
        .result
        .expect("a REJECTED record says nothing about freshness");
    assert_eq!(contributors(&doc, "<activity")[0].kind, Kind::Own);
}

#[test]
fn an_unrelated_outside_source_never_becomes_the_root_manifest() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("droid lite ambiguous {}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src/main")).unwrap();
    fs::write(
        root.join("build.gradle"),
        "plugins { id 'com.android.application' }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main/AndroidManifest.xml"),
        "<manifest>\n<application>\n</application>\n</manifest>\n",
    )
    .unwrap();
    let build = Build::new(&root, "debug");
    fs::create_dir_all(build.xml.parent().unwrap()).unwrap();
    fs::create_dir_all(build.report.parent().unwrap()).unwrap();
    fs::write(
        &build.xml,
        "<manifest>\n<application>\n</application>\n</manifest>\n",
    )
    .unwrap();
    let local = root.join("src/main/AndroidManifest.xml");
    fs::write(
        &build.report,
        format!(
            "-- Merging decision tree log ---\nmanifest\nADDED from {0}:1:1-4:12\nMERGED from /other/checkout/zzz/src/main/AndroidManifest.xml:1:1-4:12\napplication\nADDED from {0}:2:1-3:15\nMERGED from /other/checkout/zzz/src/main/AndroidManifest.xml:2:1-3:15\n",
            local.display()
        ),
    )
    .unwrap();
    let project = Project::open(&root);
    let doc = Snapshot::load(&project, &root, "debug")
        .result
        .unwrap_or_else(|r| panic!("{r:?}"));
    let sources = contributors(&doc, "<application").to_vec();
    let _ = fs::remove_dir_all(&root);
    assert_eq!(sources.len(), 2, "{sources:?}");
    assert!(sources[1].outside);
    assert_eq!(
        sources[1].path.to_str(),
        Some("/other/checkout/zzz/src/main/AndroidManifest.xml")
    );
}

#[test]
fn relocation_preserves_external_library_with_matching_module_suffix() {
    let fixture = Fixture::new("external lib");
    let cache = fixture
        .0
        .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
    let external = "/vendor/build-tree/app/src/main/AndroidManifest.xml";
    fixture.edit_report("app", "debug", |t| {
        t.replace(&cache.display().to_string(), external)
    });
    let doc = fixture.load("debug").result.unwrap();
    let source = &contributors(&doc, "<receiver")[0];
    assert_eq!(source.path.to_str(), Some(external));
    assert!(source.outside, "{source:?}");
    assert_eq!(source.kind, Kind::Library);
}

#[test]
fn missing_dependency_report_does_not_hide_newer_source() {
    let fixture = Fixture::new("missing dep");
    let feature = Build::new(&fixture.0.join("feature"), "debug");
    fs::remove_file(&feature.report).unwrap();
    // Control: with the sources unchanged the app view stays.
    assert!(fixture.load("debug").result.is_ok());
    let src = fixture.0.join("feature/src/main/AndroidManifest.xml");
    fs::File::options()
        .write(true)
        .open(&src)
        .unwrap()
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();
    assert_eq!(fixture.load("debug").result.err(), Some(Unavailable::Stale));
}

#[test]
fn an_aar_under_a_build_folder_keeps_its_links() {
    use std::io::Write as _;
    let fixture = Fixture::new("build aar");
    let archive = fixture.0.join("app/build/fixture-aar/fixture.aar");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    zip.start_file(NAME, zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(include_bytes!(
        "../tests/fixtures/merged manifest/aar/AndroidManifest.xml"
    ))
    .unwrap();
    zip.finish().unwrap();
    let cache = fixture
        .0
        .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
    fixture.edit_report("app", "debug", |t| {
        t.replace(&cache.display().to_string(), &archive.display().to_string())
    });
    let doc = fixture.load("debug").result.unwrap();
    let source = &contributors(&doc, "<receiver")[0];
    assert_eq!(source.kind, Kind::Library);
    assert_eq!(source.position, Some((3, 9)));
    assert!(crate::libs::is_archive_path(&source.path), "{source:?}");
}

/// `count` dependency modules, each merged from its own report, and an app report of about
/// `bytes` bytes. Returns the project and the last module's directory.
fn wide(root: &Path, count: usize, permissions: usize) -> Project {
    use std::fmt::Write as _;
    let mut settings = String::from("include ':app'\n");
    for i in 1..=count {
        settings += &format!("include ':m{i}'\n");
    }
    fs::create_dir_all(root.join("app/src/main")).unwrap();
    fs::write(root.join("settings.gradle"), settings).unwrap();
    fs::write(root.join("app/build.gradle"), "").unwrap();
    let app_src = root.join("app/src/main/AndroidManifest.xml");
    fs::write(&app_src, "<manifest />\n").unwrap();
    let mut xml = format!("<manifest xmlns:android=\"{ANDROID}\">\n");
    let mut report = format!(
        "-- Merging decision tree log ---\nmanifest\nADDED from {}:1:1-2:12\n",
        app_src.display()
    );
    for i in 1..=count {
        let dir = root.join(format!("m{i}"));
        fs::create_dir_all(dir.join("src/main")).unwrap();
        fs::write(dir.join("build.gradle"), "").unwrap();
        let src = dir.join("src/main/AndroidManifest.xml");
        fs::write(&src, "<manifest />\n").unwrap();
        let build = Build::new(&dir, "debug");
        let out = build.library_xml_candidates()[0].clone();
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::create_dir_all(build.report.parent().unwrap()).unwrap();
        fs::write(&out, format!("<manifest xmlns:android=\"{ANDROID}\">\n    <uses-permission android:name=\"dep.{i}\" />\n</manifest>\n")).unwrap();
        fs::write(
            &build.report,
            format!(
                "-- Merging decision tree log ---\nmanifest\nADDED from {0}:1:1-3:12\nuses-permission#dep.{i}\nADDED from {0}:2:5-45\n\tandroid:name\n\t\tADDED from {0}:2:22-42\n",
                src.display()
            ),
        )
        .unwrap();
        report += &format!("MERGED from [:m{i}] {}:1:1-3:12\n", out.display());
    }
    for i in 1..=count {
        let out =
            Build::new(&root.join(format!("m{i}")), "debug").library_xml_candidates()[0].clone();
        xml += &format!("    <uses-permission android:name=\"dep.{i}\" />\n");
        write!(report, "uses-permission#dep.{i}\nADDED from [:m{i}] {}:2:5-45\n\tandroid:name\n\t\tADDED from [:m{i}] {}:2:22-42\n", out.display(), out.display()).unwrap();
    }
    for i in 0..permissions {
        writeln!(xml, "    <uses-permission android:name=\"app.{i}\" />").unwrap();
        writeln!(report, "uses-permission#app.{i}\nADDED from {0}:1:5-60\n\tandroid:name\n\t\tADDED from {0}:1:22-57", app_src.display()).unwrap();
    }
    xml.push_str("</manifest>\n");
    let build = Build::new(&root.join("app"), "debug");
    fs::create_dir_all(build.xml.parent().unwrap()).unwrap();
    fs::create_dir_all(build.report.parent().unwrap()).unwrap();
    fs::write(&build.xml, xml).unwrap();
    fs::write(&build.report, report).unwrap();
    Project::open(root)
}

#[test]
fn a_graph_of_400_modules_and_a_megabyte_report_loads_with_exact_links() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("droid lite wide {}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let project = wide(&root, 400, 7000);
    let report_len = fs::metadata(Build::new(&root.join("app"), "debug").report)
        .unwrap()
        .len();
    let start = std::time::Instant::now();
    let snapshot = Snapshot::load(&project, &root.join("app"), "debug");
    let elapsed = start.elapsed();
    let doc = snapshot.result.as_ref().unwrap_or_else(|r| panic!("{r:?}"));
    eprintln!("400 modules, {report_len} byte report: {elapsed:?}");
    assert!(report_len > 1_000_000, "{report_len}");
    // The first and the last dependency link to their own sources; so does the last app entry.
    for (token, path, at) in [
        ("dep.1\"", "m1/src/main/AndroidManifest.xml", (2, 22)),
        ("dep.400\"", "m400/src/main/AndroidManifest.xml", (2, 22)),
    ] {
        let sources = &doc.link_at(doc.xml.find(token).unwrap()).unwrap().sources;
        assert_eq!(sources.len(), 1, "{token}");
        assert_eq!(sources[0].path.as_ref(), root.join(path), "{token}");
        assert_eq!(sources[0].position, Some(at), "{token}");
    }
    let last = doc.link_at(doc.xml.rfind("app.6999").unwrap()).unwrap();
    assert_eq!(
        last.sources[0].path.as_ref(),
        root.join("app/src/main/AndroidManifest.xml")
    );
    let _ = fs::remove_dir_all(&root);
    assert!(elapsed < std::time::Duration::from_secs(30), "{elapsed:?}");
}

#[test]
fn a_record_with_another_checkout_prefix_is_not_mapped_in() {
    let fixture = Fixture::new("two prefixes");
    let src = fixture
        .0
        .join("feature/src/main/AndroidManifest.xml")
        .display()
        .to_string();
    let a = "/old/A/feature/src/main/AndroidManifest.xml";
    let b = "/other/B/feature/src/main/AndroidManifest.xml";
    fixture.edit_report("feature", "debug", |t| {
        t.replace(&format!("{src}:3:9-67"), &format!("{b}:3:9-67"))
            .replace(&src, a)
    });
    let doc = fixture.load("debug").result.unwrap();
    let activity = &contributors(&doc, "<activity")[1];
    assert!(activity.outside, "{activity:?}");
    assert_eq!(activity.path.to_str(), Some(b));
    let enabled = &contributors(&doc, "android:enabled")[0];
    assert!(!enabled.outside, "{enabled:?}");
    assert_eq!(
        enabled.path.as_ref(),
        fixture.0.join("feature/src/main/AndroidManifest.xml")
    );
}

#[test]
fn a_configured_external_manifest_is_not_mapped_to_a_local_suffix() {
    let fixture = Fixture::new("configured");
    let src = fixture
        .0
        .join("feature/src/main/AndroidManifest.xml")
        .display()
        .to_string();
    let vendor = "/vendor/feature/src/main/AndroidManifest.xml";
    fs::write(
        fixture.0.join("feature/build.gradle"),
        "plugins { id 'com.android.library' }\nandroid { sourceSets { main { manifest.srcFile '/vendor/feature/src/main/AndroidManifest.xml' } } }\n",
    )
    .unwrap();
    fixture.edit_report("feature", "debug", |t| t.replace(&src, vendor));
    let doc = fixture.load("debug").result.unwrap();
    let activity = &contributors(&doc, "<activity")[1];
    assert!(activity.outside, "{activity:?}");
    assert_eq!(activity.path.to_str(), Some(vendor));
}

#[test]
fn rejected_records_do_not_vote_for_the_checkout_prefix() {
    let fixture = Fixture::new("votes");
    let src = fixture
        .0
        .join("feature/src/main/AndroidManifest.xml")
        .display()
        .to_string();
    let a = "/old/A/feature/src/main/AndroidManifest.xml";
    let b = "/other/B/feature/src/main/AndroidManifest.xml";
    fixture.edit_report("feature", "debug", |t| {
        let rejected: String = (1..=60)
            .map(|i| format!("REJECTED from {b}:{i}:1-9\n"))
            .collect();
        t.replace(&src, a).replacen(
            "activity#",
            &format!("service#example.rejected\n{rejected}activity#"),
            1,
        )
    });
    let doc = fixture.load("debug").result.unwrap();
    let enabled = &contributors(&doc, "android:enabled")[0];
    assert!(!enabled.outside, "{enabled:?}");
    assert_eq!(
        enabled.path.as_ref(),
        fixture.0.join("feature/src/main/AndroidManifest.xml")
    );
}

#[test]
fn two_spellings_of_one_dependency_artifact_keep_all_links() {
    let fixture = Fixture::new("spellings");
    let out = Build::new(&fixture.0.join("feature"), "debug").library_xml_candidates()[0].clone();
    let alias = fixture
        .0
        .join("feature/../feature")
        .join(out.strip_prefix(fixture.0.join("feature")).unwrap());
    fixture.edit_report("app", "debug", |t| {
        t.replace(
            &format!("{}:12:13-35", out.display()),
            &format!("{}:12:13-35", alias.display()),
        )
    });
    let doc = fixture.load("debug").result.unwrap();
    assert_eq!(contributors(&doc, "<activity")[1].position, Some((3, 9)));
    assert_eq!(
        contributors(&doc, "android:enabled")[0].position,
        Some((3, 42))
    );
}

#[test]
fn an_outside_file_guards_only_its_own_jump() {
    let fixture = Fixture::new("outside stamp");
    let outside = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("droid lite stamped {}", std::process::id()));
    fs::create_dir_all(&outside).unwrap();
    let file = outside.join("AndroidManifest.xml");
    fs::write(
        &file,
        fs::read_to_string(fixture.0.join("feature/src/main/AndroidManifest.xml")).unwrap(),
    )
    .unwrap();
    let cache = fixture
        .0
        .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
    // The library is a file outside the project (no label cache, no module).
    fixture.edit_report("app", "debug", |t| {
        t.replace(
            &format!("[example.fixture:library:1.0] {}", cache.display()),
            &format!("[:ghost] {}", file.display()),
        )
    });
    let snapshot = fixture.load("debug");
    let own = fixture.0.join("app/src/main/AndroidManifest.xml");
    let checker = snapshot.checker();
    assert!(checker.is_current(&file) && checker.is_current(&own));
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();
    assert!(
        !checker.is_current(&file),
        "the changed outside file is not followed"
    );
    assert!(checker.is_current(&own), "the other contributors still are");
    assert!(
        !inputs_changed(&snapshot.watch()),
        "the whole view is not stale"
    );
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn a_key_shared_by_two_parents_needs_parent_range_evidence() {
    let fixture = Fixture::new("shared key");
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/AndroidManifest.xml");
    let meta = |value: &str| {
        format!(
            "            <meta-data android:name=\"android.support.PARENT_ACTIVITY\" android:value=\"{value}\" />\n"
        )
    };
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    </application>\n",
        &format!(
            "        <activity android:name=\"example.fixture.app.One\">\n{}        </activity>\n        <activity android:name=\"example.fixture.app.Two\">\n{}        </activity>\n    </application>\n",
            meta(".A"),
            meta(".B")
        ),
    );
    fs::write(&build.xml, xml).unwrap();
    // AGP records the shared `meta-data` key once, under the first activity.
    fixture.edit_report("app", "debug", |t| {
        let s = src.display();
        format!(
            "{t}activity#example.fixture.app.One\nADDED from {s}:10:9-14:20\n\tandroid:name\n\t\tADDED from {s}:10:19-60\nactivity#example.fixture.app.Two\nADDED from {s}:15:9-19:20\n\tandroid:name\n\t\tADDED from {s}:15:19-60\nmeta-data#android.support.PARENT_ACTIVITY\nADDED from {s}:12:13-70\n\tandroid:value\n\t\tADDED from {s}:12:50-66\n"
        )
    });
    let doc = fixture.load("debug").result.unwrap();
    let first = doc.xml.find("<meta-data").unwrap();
    let second = doc.xml.rfind("<meta-data").unwrap();
    assert_eq!(
        doc.link_at(first).unwrap().sources[0].position,
        Some((12, 13))
    );
    assert!(
        doc.link_at(second).unwrap().sources.is_empty(),
        "the second activity's metadata must not jump to the first activity's"
    );
    let value = doc.xml[second..].find("android:value").unwrap() + second;
    assert!(doc.link_at(value).unwrap().sources.is_empty());
}

#[test]
fn an_outside_file_edited_before_the_view_opens_keeps_its_jump_off() {
    let fixture = Fixture::new("outside early");
    let outside = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("droid lite early {}", std::process::id()));
    fs::create_dir_all(&outside).unwrap();
    let file = outside.join("AndroidManifest.xml");
    fs::write(&file, "<manifest />\n").unwrap();
    let cache = fixture
        .0
        .join(".gradle/caches/transforms/fixture/transformed/library/AndroidManifest.xml");
    fixture.edit_report("app", "debug", |t| {
        t.replace(
            &format!("[example.fixture:library:1.0] {}", cache.display()),
            &format!("[:ghost] {}", file.display()),
        )
    });
    // The outside file is edited after the report that holds its coordinates was written.
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();
    let snapshot = fixture.load("debug");
    assert!(snapshot.result.is_ok());
    let checker = snapshot.checker();
    assert!(
        !checker.is_current(&file),
        "its coordinates are older than the file"
    );
    assert!(checker.is_current(&fixture.0.join("app/src/main/AndroidManifest.xml")));
    let _ = fs::remove_dir_all(&outside);
}

/// One filter with two `data` that AGP records once, at the first.
fn two_data(fixture: &Fixture) -> Manifest {
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/DataManifest.xml");
    let text = "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n  <application>\n    <activity android:name=\"example.fixture.app.D\">\n      <intent-filter>\n        <data android:scheme=\"https\" android:host=\"one.example\"/>\n        <data android:scheme=\"https\" android:host=\"two.example\"/>\n      </intent-filter>\n    </activity>\n  </application>\n</manifest>\n";
    fs::write(&src, text).unwrap();
    let activity = "    <activity android:name=\"example.fixture.app.D\">\n      <intent-filter>\n        <data android:scheme=\"https\" android:host=\"one.example\"/>\n        <data android:scheme=\"https\" android:host=\"two.example\"/>\n      </intent-filter>\n    </activity>\n";
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    </application>\n",
        &format!("{activity}    </application>\n"),
    );
    fs::write(&build.xml, xml).unwrap();
    let s = src.display();
    // One `data` record, as AGP writes it for the shared key, points at the first element.
    fixture.edit_report("app", "debug", |t| {
        format!("{t}activity#example.fixture.app.D\nADDED from {s}:3:5-8:16\n\tandroid:name\n\t\tADDED from {s}:3:15-50\nintent-filter#data:host:one.example+data:host:two.example+data:scheme:https+data:scheme:https\nADDED from {s}:4:7-7:22\ndata\nADDED from {s}:5:9-67\n\tandroid:host\n\t\tADDED from {s}:5:38-62\n\tandroid:scheme\n\t\tADDED from {s}:5:15-36\n")
    });
    fixture.load("debug").result.unwrap()
}

#[test]
fn repeated_data_elements_each_link_to_their_own_source_line() {
    let fixture = Fixture::new("two data");
    let doc = two_data(&fixture);
    let first = doc.xml.find("<data").unwrap();
    let second = doc.xml.rfind("<data").unwrap();
    assert_eq!(
        doc.link_at(first).unwrap().sources[0].position,
        Some((5, 9))
    );
    assert_eq!(
        doc.link_at(second).unwrap().sources[0].position,
        Some((6, 9))
    );
    let host = |from: usize| doc.xml[from..].find("android:host").unwrap() + from;
    assert_eq!(
        doc.link_at(host(first)).unwrap().sources[0].position,
        Some((5, 38))
    );
    assert_eq!(
        doc.link_at(host(second)).unwrap().sources[0].position,
        Some((6, 38))
    );
}

#[test]
fn repeated_elements_whose_source_count_differs_stay_unlinked() {
    let fixture = Fixture::new("two data off");
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/DataManifest.xml");
    // The source has only one `data`, the merged XML two.
    fs::write(&src, "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n  <application>\n    <activity android:name=\"example.fixture.app.D\">\n      <intent-filter>\n        <data android:scheme=\"https\"/>\n      </intent-filter>\n    </activity>\n  </application>\n</manifest>\n").unwrap();
    let activity = "    <activity android:name=\"example.fixture.app.D\">\n      <intent-filter>\n        <data android:scheme=\"https\"/>\n        <data android:scheme=\"https\"/>\n      </intent-filter>\n    </activity>\n";
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    </application>\n",
        &format!("{activity}    </application>\n"),
    );
    fs::write(&build.xml, xml).unwrap();
    let s = src.display();
    fixture.edit_report("app", "debug", |t| {
        format!("{t}activity#example.fixture.app.D\nADDED from {s}:3:5-7:16\nintent-filter#data:scheme:https+data:scheme:https\nADDED from {s}:4:7-6:22\ndata\nADDED from {s}:5:9-45\n")
    });
    let doc = fixture.load("debug").result.unwrap();
    let first = doc.xml.find("<data").unwrap();
    let second = doc.xml.rfind("<data").unwrap();
    assert!(doc.link_at(first).unwrap().sources.is_empty());
    assert!(doc.link_at(second).unwrap().sources.is_empty());
}

#[test]
fn a_script_that_changed_since_an_earlier_load_makes_the_merge_stale() {
    let fixture = Fixture::new("script");
    let script = fixture.0.join("feature/build.gradle");
    let project = Project::open(&fixture.0);
    let load = |baseline: &ScriptHashes| {
        Snapshot::load_with(
            &project,
            &fixture.0.join("app"),
            "debug",
            &AtomicBool::new(false),
            baseline,
        )
    };
    // An earlier load saw the script as it was.
    let first = load(&ScriptHashes::new());
    assert!(first.result.is_ok());
    let baseline = first.script_hashes().clone();
    assert!(baseline.contains_key(&script));
    let touch = |script: &Path| {
        fs::File::options()
            .write(true)
            .open(script)
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
    };
    // Touched, same content (a checkout): the view stays.
    touch(&script);
    assert!(load(&baseline).result.is_ok());
    // Edited, in any spelling (here a nested block, then its removal): stale.
    fs::write(
        &script,
        "plugins { id 'com.android.library' }\nandroid { sourceSets.named(\"main\") { manifest { srcFile(\"x.xml\") } } }\n",
    )
    .unwrap();
    touch(&script);
    assert_eq!(load(&baseline).result.err(), Some(Unavailable::Stale));
}

#[test]
fn a_nested_manifest_override_keeps_a_path_outside() {
    let fixture = Fixture::new("nested override");
    let src = fixture
        .0
        .join("feature/src/main/AndroidManifest.xml")
        .display()
        .to_string();
    let shared = "/vendor/shared/feature/src/main/AndroidManifest.xml";
    fs::write(
        fixture.0.join("feature/build.gradle"),
        "plugins { id 'com.android.library' }\nandroid { sourceSets.named(\"main\") { manifest { srcFile(\"../shared/feature/src/main/AndroidManifest.xml\") } } }\n",
    )
    .unwrap();
    fixture.edit_report("feature", "debug", |t| t.replace(&src, shared));
    let doc = fixture.load("debug").result.unwrap();
    let activity = &contributors(&doc, "<activity")[1];
    assert!(activity.outside, "{activity:?}");
    assert_eq!(activity.path.to_str(), Some(shared));
}

#[test]
fn an_agp_generated_file_with_any_name_is_protected() {
    let fixture = Fixture::new("generated name");
    let temp = fixture.0.join(
        "feature/build/intermediates/tmp/ProcessLibraryManifest/debug/tempAndroidManifest123.xml",
    );
    assert!(protected(Some(&fixture.0), &temp));
    assert!(!protected(
        Some(&fixture.0),
        &fixture.0.join("feature/src/main/Other.xml")
    ));
}

#[test]
fn a_repeated_action_is_found_in_its_own_filter() {
    let fixture = Fixture::new("two actions");
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/DataManifest.xml");
    let ns = "xmlns:android=\"http://schemas.android.com/apk/res/android\"";
    let filters = "      <intent-filter>\n        <action android:name=\"android.intent.action.VIEW\"/>\n        <data android:host=\"one.example\"/>\n      </intent-filter>\n      <intent-filter>\n        <action android:name=\"android.intent.action.VIEW\"/>\n        <data android:host=\"two.example\"/>\n      </intent-filter>\n";
    fs::write(&src, format!("<manifest {ns}>\n  <application>\n    <activity android:name=\"example.fixture.app.D\">\n{filters}    </activity>\n  </application>\n</manifest>\n")).unwrap();
    let activity = format!(
        "    <activity android:name=\"example.fixture.app.D\">\n{filters}    </activity>\n"
    );
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    </application>\n",
        &format!("{activity}    </application>\n"),
    );
    fs::write(&build.xml, xml).unwrap();
    let s = src.display();
    // AGP wrote one `action` record: it lies in the first filter only.
    fixture.edit_report("app", "debug", |t| {
        format!("{t}activity#example.fixture.app.D\nADDED from {s}:3:5-12:16\nintent-filter#action:name:android.intent.action.VIEW+data:host:one.example\nADDED from {s}:4:7-7:22\nintent-filter#action:name:android.intent.action.VIEW+data:host:two.example\nADDED from {s}:8:7-11:22\naction#android.intent.action.VIEW\nADDED from {s}:5:9-60\n\tandroid:name\n\t\tADDED from {s}:5:17-58\n")
    });
    let doc = fixture.load("debug").result.unwrap();
    let first = doc.xml.find("<action").unwrap();
    let second = doc.xml.rfind("<action").unwrap();
    assert_eq!(
        doc.link_at(first).unwrap().sources[0].position,
        Some((5, 9))
    );
    assert_eq!(
        doc.link_at(second).unwrap().sources[0].position,
        Some((9, 9))
    );
    let name = |from: usize| doc.xml[from..].find("android:name").unwrap() + from;
    assert_eq!(
        doc.link_at(name(second)).unwrap().sources[0].position,
        Some((9, 17))
    );
}

#[test]
fn a_missing_dependency_report_makes_the_membership_incomplete() {
    let fixture = Fixture::new("incomplete dep");
    assert!(fixture.load("debug").complete());
    fs::remove_file(Build::new(&fixture.0.join("feature"), "debug").report).unwrap();
    let snapshot = fixture.load("debug");
    assert!(snapshot.result.is_ok());
    assert!(!snapshot.complete());
}

#[test]
fn a_plain_build_script_touched_after_the_merge_keeps_the_view() {
    let fixture = Fixture::new("plain script");
    fs::File::options()
        .write(true)
        .open(fixture.0.join("feature/build.gradle"))
        .unwrap()
        .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();
    assert!(
        fixture.load("debug").result.is_ok(),
        "a checkout touches scripts"
    );
}

#[test]
fn a_shared_key_record_must_come_from_an_element_with_the_same_parent_tag() {
    let fixture = Fixture::new("parent tag");
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/DataManifest.xml");
    let ns = "xmlns:android=\"http://schemas.android.com/apk/res/android\"";
    fs::write(&src, format!("<manifest {ns}>\n  <application>\n    <meta-data android:name=\"n\" android:value=\"v\"/>\n  </application>\n</manifest>\n")).unwrap();
    // A library put one `meta-data` straight under `manifest`; the app has one under `application`.
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    <application android:label=\"Fixture\" >\n",
        "    <meta-data android:name=\"n\" android:value=\"v\" />\n    <application android:label=\"Fixture\" >\n        <meta-data android:name=\"n\" android:value=\"v\" />\n",
    );
    assert!(xml.matches("<meta-data").count() == 2, "fixture shape");
    fs::write(&build.xml, xml).unwrap();
    let s = src.display();
    fixture.edit_report("app", "debug", |t| {
        format!("{t}manifest\nADDED from {s}:1:1-5:12\napplication\nADDED from {s}:2:3-4:17\nmeta-data#n\nADDED from {s}:3:5-50\n")
    });
    let doc = fixture.load("debug").result.unwrap();
    let first = doc.xml.find("<meta-data").unwrap();
    let second = doc.xml.rfind("<meta-data").unwrap();
    assert!(
        doc.link_at(first).unwrap().sources.is_empty(),
        "under manifest: not the application's"
    );
    assert_eq!(
        doc.link_at(second).unwrap().sources[0].position,
        Some((3, 5))
    );
}

/// Two activities with the same deep-link filter. AGP records the filter, its `action` and its
/// `data` once, under the first activity. `two_source` is the file the report names for the
/// second activity.
fn identical_filters(fixture: &Fixture, two_source: Option<&str>) -> Manifest {
    let build = Build::new(&fixture.0.join("app"), "debug");
    let src = fixture.0.join("app/src/main/DataManifest.xml");
    let ns = "xmlns:android=\"http://schemas.android.com/apk/res/android\"";
    let filter = "      <intent-filter>\n        <action android:name=\"android.intent.action.VIEW\"/>\n        <data android:host=\"same.example\"/>\n      </intent-filter>\n";
    let activity = |name: &str| {
        format!("    <activity android:name=\"example.fixture.app.{name}\">\n{filter}    </activity>\n")
    };
    let both = format!("{}{}", activity("One"), activity("Two"));
    fs::write(
        &src,
        format!("<manifest {ns}>\n  <application>\n{both}  </application>\n</manifest>\n"),
    )
    .unwrap();
    let xml = fs::read_to_string(&build.xml).unwrap().replace(
        "    </application>\n",
        &format!("{both}    </application>\n"),
    );
    fs::write(&build.xml, xml).unwrap();
    let s = src.display().to_string();
    let two = two_source.map_or(s.clone(), |name| {
        let other = fixture.0.join("app/src/main").join(name);
        fs::write(&other, format!("<manifest {ns}>\n  <application>\n    <activity android:name=\"example.fixture.app.Two\">\n    </activity>\n  </application>\n</manifest>\n")).unwrap();
        other.display().to_string()
    });
    let two_range = if two_source.is_some() {
        "3:5-4:16"
    } else {
        "9:5-14:16"
    };
    fixture.edit_report("app", "debug", |t| {
        format!("{t}activity#example.fixture.app.One\nADDED from {s}:3:5-8:16\nactivity#example.fixture.app.Two\nADDED from {two}:{two_range}\nintent-filter#action:name:android.intent.action.VIEW+data:host:same.example\nADDED from {s}:4:7-7:22\naction#android.intent.action.VIEW\nADDED from {s}:5:9-60\n\tandroid:name\n\t\tADDED from {s}:5:17-58\ndata\nADDED from {s}:6:9-45\n\tandroid:host\n\t\tADDED from {s}:6:15-42\n")
    });
    fixture.load("debug").result.unwrap()
}

#[test]
fn identical_filters_jump_to_their_own_action_and_data() {
    let fixture = Fixture::new("identical filters");
    let doc = identical_filters(&fixture, None);
    let two = doc.xml.find("example.fixture.app.Two").unwrap();
    let at = |token: &str, from: usize| {
        let i = doc.xml[from..].find(token).unwrap() + from;
        doc.link_at(i).unwrap().sources.first().map(|s| s.position)
    };
    // The first activity's links are the recorded ones.
    let one = doc.xml.find("example.fixture.app.One").unwrap();
    assert_eq!(at("<action", one), Some(Some((5, 9))));
    assert_eq!(at("android:host", one), Some(Some((6, 15))));
    // The second activity's filter, action, data and host are found in its own source element.
    assert_eq!(at("<intent-filter", two), Some(Some((10, 7))));
    assert_eq!(at("<action", two), Some(Some((11, 9))));
    let action = doc.xml[two..].find("<action").unwrap() + two;
    assert_eq!(at("android:name", action), Some(Some((11, 17))));
    assert_eq!(at("<data", two), Some(Some((12, 9))));
    assert_eq!(at("android:host", two), Some(Some((12, 15))));
}

#[test]
fn an_unplaced_filter_never_hands_its_children_another_activitys_record() {
    let fixture = Fixture::new("unplaced filter");
    // The second activity comes from a file without the filter: nothing proves where its filter
    // is, so neither it nor its children may jump into the first activity.
    let doc = identical_filters(&fixture, Some("TwoManifest.xml"));
    let two = doc.xml.find("example.fixture.app.Two").unwrap();
    for token in ["<intent-filter", "<action", "android:name=\"android.intent", "<data", "android:host"] {
        let i = doc.xml[two..].find(token).unwrap() + two;
        assert!(
            doc.link_at(i).unwrap().sources.is_empty(),
            "{token} of the second activity: {:?}",
            doc.link_at(i).unwrap().sources
        );
    }
}

#[test]
fn manifest_freshness_after_agp_rebuild_and_source_set_change() {
    let fixture = Fixture::new("rerun");
    let project = Project::open(&fixture.0);
    let load = |baseline: &ScriptHashes| {
        Snapshot::load_with(
            &project,
            &fixture.0.join("app"),
            "debug",
            &AtomicBool::new(false),
            baseline,
        )
    };
    let first = load(&ScriptHashes::new());
    assert!(first.result.is_ok());
    let baseline = first.script_hashes().clone();
    let later = SystemTime::now() + std::time::Duration::from_secs(30);
    let rewrite = |path: &Path, text: &str| {
        fs::write(path, text).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(later)
            .unwrap();
    };
    // The feature's manifest task ran again with unchanged inputs: same bytes, newer times.
    let feature = Build::new(&fixture.0.join("feature"), "debug");
    let xml = feature.library_xml_candidates()[0].clone();
    let merged = fs::read_to_string(&xml).unwrap();
    for path in [&feature.report, &xml] {
        rewrite(path, &fs::read_to_string(path).unwrap());
    }
    assert!(
        load(&baseline).result.is_ok(),
        "the same outputs keep the app's merge"
    );
    assert_eq!(
        load(&ScriptHashes::new()).result.err(),
        Some(Unavailable::Stale),
        "with no earlier load the rewrite cannot be told from a change"
    );
    // A real change of the feature's merged XML makes the app's merge stale.
    rewrite(&xml, &merged.replace("</manifest>", "<!-- changed --></manifest>"));
    assert_eq!(load(&baseline).result.err(), Some(Unavailable::Stale));

    // Before the first open, the app's script moved its manifest: the old merge is not trusted.
    let fixture = Fixture::new("moved source set");
    let script = fixture.0.join("app/build.gradle");
    let text = fs::read_to_string(&script).unwrap().replace(
        "    defaultConfig { minSdk 23 }\n",
        "    defaultConfig { minSdk 23 }\n    sourceSets { main { manifest.srcFile 'src/custom/AndroidManifest.xml' } }\n",
    );
    rewrite(&script, &text);
    assert_eq!(fixture.load("debug").result.err(), Some(Unavailable::Stale));
}

#[test]
fn the_exact_link_check_passes_the_fixtures() {
    let fixture = Fixture::new("exact check");
    let (elements, attributes) = assert_exact_links(&fixture.load("debug").result.unwrap());
    assert!(elements > 5 && attributes > 5, "{elements} {attributes}");
    let fixture = Fixture::new("exact two data");
    assert!(assert_exact_links(&two_data(&fixture)).1 > 0);
    let fixture = Fixture::new("exact filters");
    assert!(assert_exact_links(&identical_filters(&fixture, None)).1 > 0);
}

#[test]
fn the_exact_link_check_rejects_a_sibling_attribute_link() {
    let fixture = Fixture::new("exact sibling");
    let mut doc = two_data(&fixture);
    // Point the second `android:host` at the first one: same name, same tag, other value.
    let second = doc.xml.rfind("<data").unwrap();
    let host = doc.xml[second..].find("android:host").unwrap() + second;
    let span = doc
        .spans
        .iter_mut()
        .find(|span| span.range.contains(&host))
        .unwrap();
    let mut sources = span.sources.to_vec();
    assert_eq!(sources[0].position, Some((6, 38)));
    sources[0].position = Some((5, 38));
    span.sources = sources.into();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_exact_links(&doc);
    }));
    assert!(caught.is_err(), "a link to the sibling's host must fail the check");
}

/// Moves the first link of the span at `token` (searched from `from`) to `position`.
fn relink(doc: &mut Manifest, token: &str, from: usize, position: (u32, u32)) {
    let at = doc.xml[from..].find(token).unwrap() + from;
    let span = doc
        .spans
        .iter_mut()
        .find(|span| span.range.contains(&at))
        .unwrap();
    let mut sources = span.sources.to_vec();
    sources[0].position = Some(position);
    span.sources = sources.into();
}

fn check_fails(doc: &Manifest) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_exact_links(doc);
    }))
    .is_err()
}

/// Takes every link off the attributes of the element at `token` (searched from `from`), so only
/// the element's own link is checked.
fn unlink_attributes(doc: &mut Manifest, token: &str, from: usize) {
    let start = doc.xml[from..].find(token).unwrap() + from;
    let end = doc.xml[start..].find('>').unwrap() + start;
    for span in doc.spans.iter_mut() {
        if span.range.start > start + token.len() && span.range.start < end {
            span.sources = Arc::from([]);
        }
    }
}

#[test]
fn the_exact_link_check_rejects_a_sibling_element_or_another_parents_child() {
    // mm9 #8: element identity (a `<data>` sibling) and parent identity (another filter's
    // action), each with the attribute links off so the element rule alone must catch it
    let fixture = Fixture::new("exact sibling element");
    let mut doc = two_data(&fixture);
    let second = doc.xml.rfind("<data").unwrap();
    assert!(!check_fails(&doc), "the control passes");
    relink(&mut doc, "<data", second, (5, 9));
    unlink_attributes(&mut doc, "<data", second);
    assert!(check_fails(&doc), "the second <data> linked to the first");
    let fixture = Fixture::new("exact other parent");
    let mut doc = identical_filters(&fixture, None);
    let two = doc.xml.find("example.fixture.app.Two").unwrap();
    assert!(!check_fails(&doc), "the control passes");
    relink(&mut doc, "<action", two, (5, 9));
    unlink_attributes(&mut doc, "<action", two);
    assert!(check_fails(&doc), "the second filter's action linked to the first filter's");
}
