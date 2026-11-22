# Merged Manifest fixture

The app merges its main and release source sets with a feature module and a
manifest-only AAR. The fixture covers Android merger directives, generated SDK
attributes, and source paths containing spaces.

The snapshots in `outputs/` came from the AGP 9.2.1 manifest merger. The tests
replace `@FIXTURE@` with the temporary project path and place the AAR manifest
under a fixture Gradle transform cache so the checks are independent of a local
Android SDK or Gradle cache.

The `nosrc` module has no `src/main/AndroidManifest.xml`. As in a real AGP run, its report points at a
`tempAndroidManifest*.xml` under `build/intermediates/tmp`, which AGP deletes after the merge. Library
modules write their merged manifest to `processDebugManifest` (apps use `processDebugMainManifest`).

The `nosrc` outputs are hand-written to the shape of an AGP report: AGP 9.2.1's fallback manifest for a module without a source manifest is an empty `<manifest>` with a namespace declaration, so the `example.permission.NOSRC` element in them is a synthetic extra that exercises the deleted-temp-path handling. It is not captured AGP output.
