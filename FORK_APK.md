# Putting vsbridge into an Android build, with GitHub's runners doing the compiling

You picked the CI route. This is the whole path, with the one place it needs a change to the
port's own build script spelled out, and the exact things that prove it worked.

Everything here runs on GitHub. Nothing needs a phone, an SDK or a Rust toolchain on your machine
— the fork's `native-mods` workflow installs the NDK, Rust for `aarch64-linux-android` and
`cargo-ndk`, builds the game library with the mod compiled in, and uploads both the library and a
whole APK.

---

## Why a patch at all

`vsbridge` is an `[api]` **trait mod**: a Rust crate with `impl horizon_client::mod_api::Hooks`.
That is a supported shape — `packaging/android/native_stage_bundles.py` finds the `[api]` table in
a bundle's `horizon-mixin.toml`, generates a crate for it, adds it to `crates/horizon-android`,
and calls `horizon_native_mod_<n>_vsbridge::hooks()` from `android_main.rs`. I ran that script on
our bundle and it does exactly that.

Two things follow from how it generates the crate:

1. **It copies only `src/`.** So the VS catalogue and the starter block map live in `src/data/` in
   this repository, and `include_bytes!` compiles them into the library. (In the `.hmod` they sit
   at `engine/data/`, the only place `docs/api/mod-files.md` allows them — `tools/pack.sh` rewrites
   that one path when packing. Both layouts are built from the same source.)
2. **It writes its own `Cargo.toml`** with horizon-client, serde, serde_json, glam, log and toml —
   and no `flate2`. vsbridge needs `flate2`: VS sends LOD sections as zlib blobs (opcode `0x95`)
   and the catalogue is gzipped. There is no way around that dependency on the client;
   decompressing on the VS side would change Protocol v14, and the frozen server mod speaks v14.

So the fork needs one line added to `native_stage_bundles.py`. That is
`fork/patches/native_stage_bundles-flate2.diff`, and `fork/apply.sh` applies it for you.

---

## Steps

**1. Fork** `GoyDevv/Horizon-Android` (branch `android`) and clone your fork somewhere with a
computer — a laptop, or the VM.

```bash
git clone --branch android https://github.com/<you>/Horizon-Android
cd Horizon-Android
```

**2. Apply this patch** (it only adds files and one line; it does not touch game source):

```bash
unzip -o vsbridge-fork-patch.zip -d /tmp
/tmp/fork/apply.sh .
```

It prints what it did. Expected:

```
== bundle
  native-mods/vsbridge/horizon-native.json
  native-mods/vsbridge/mixins/vsbridge/horizon-mixin.toml
  native-mods/vsbridge/mixins/vsbridge/src/…            (18 files, catalogue included)
== prebuilt.txt
  added vsbridge
== flate2 in the generated [api] manifest
  patched
```

**3. Commit, push, and tag.** The workflow checks out `ref: v<version>`, and a fork does not inherit
the upstream tags, so make one:

```bash
git add -A && git commit -m "native-mods: vsbridge, and flate2 for [api] mods"
git push origin android
git tag v1.0.2        # any version you like, as long as the tag exists in your fork
git push origin v1.0.2
```

**4. Run the workflow.** On GitHub: **Actions → native-mods → Run workflow**

| input | value |
|---|---|
| `version` | `1.0.2` — the tag without the `v` |
| `mods` | `vsbridge` |

(Leave `mods` empty to build everything in `native-mods/prebuilt.txt` — which now includes
`vsbridge` alongside `wrench`.)

**5. Wait.** `timeout-minutes: 150`. It installs build-tools 35, platform 36, NDK 28.2.13676358,
Rust's `aarch64-linux-android` target and `cargo-ndk`, adds a swap file, and runs

```bash
bash tools/packaging/android/native_build.sh source out tools/native-mods/vsbridge/mixins/vsbridge
```

Two ways to tell early whether it will get past the mod:

* `native_build: build <key> of <commit> with vsbridge` — the bundle was read and staged.
* `Checking horizon_native_mod_0_vsbridge` in the cargo output — our crate compiled against that
  build's `horizon-client`. A trait mismatch would fail here, with the method named; nothing else
  in the run can fail because of the mod.

**6. Collect.** The run's artifacts hold three files:

| file | what it is |
|---|---|
| `v1.0.2__vsbridge.apk` | **the whole game with the mod inside** — install this |
| `v1.0.2__vsbridge.so` | the same game library alone, for the swap path below |
| `v1.0.2__vsbridge.json` | what went in, the library's SHA-256 and size |

Installing the APK is the short way: one file, no root, no file manager. The `.so` is for players
who keep their existing install and let the game swap the library:

```
/data/data/dev.horizon.android/files/native/<KEY>/libhorizon_android.so
/data/data/dev.horizon.android/files/native/<KEY>/for      # the APK's versionName, e.g. 1.0.2
/data/data/dev.horizon.android/files/native/current        # the text <KEY>
```

`NativeMods.chosen()` refuses a build whose `for` does not equal the installed APK's versionName,
so that path is only worth it after you have installed a matching APK once.

---

## What proves it is running

1. **Options → Mods** lists *Vsbridge 0.1.0* with a **Settings** page of its own (that is
   `native_settings`), not the greyed "installed, not in this game" row.
2. Logcat shows, once:
   ```
   [vsbridge] 0.1.0 loaded: trait mod hooks() called by the launcher's executable
   [vsbridge] far-field renderer installed
   ```
3. `<files>/vsbridge/status.txt` exists and is rewritten as the session goes — the file the mod
   writes because you have no log access.
4. `/v` now lists `/vslod` (and `/vstatus`), not just `/version`.
5. **Mods** also now shows a `vsbridge` mapping line in `status.txt`:
   `mapping 846 blocks from the bundled starter map` — no `config/vsbridge/blocks.json` is needed
   any more, though writing one overrides the starter map key by key.

## If the build fails

| where | means | fix |
|---|---|---|
| `not in native-mods/` | the bundle is in the wrong place | `native-mods/vsbridge/mixins/vsbridge/horizon-mixin.toml` must exist |
| `has no horizon-mixin.toml` | `apply.sh` copied a partial tree | re-run it against a clean clone |
| `error[E0046]`/`E0407` at `horizon_native_mod_0_vsbridge` | the trait gained or dropped a method between the commit we build against (`faf034f`) and that tag | `src/horizon/host.rs` — the compiler names the method; the 7 we implement (`frame`, `tick`, `command`, `commands`, `register_commands`, `chunk_load`, `client_level_load`) all exist in the `android` branch's `mod_api/generated.rs` today |
| `unresolved import flate2` | `apply.sh`'s patch did not take | apply `fork/patches/native_stage_bundles-flate2.diff` by hand |
| `No space left on device` | the runner, not the mod | re-run; the workflow already adds a 10–20 GB swap file |

Compiles verified before this was written, on the VM, both ways:

* **CI shape** — crate generated exactly as `wire_api()` writes it (horizon-client, serde,
  serde_json, glam, log, toml, flate2), `src/` only, `edition = "2024"`:
  `cargo check` → `Finished`, no warnings from the mod.
* **Bundle shape** — `unpacked .hmod` → `cargo check` → `Finished`.

## What this does and does not give you

It gives you the mod running on the phone: the mirror, the far field, `/vslod`, the status file,
the settings page. What it does not give you is Vintage Story's *look*: a Horizon mod cannot add
textures (the renderer samples the game's own atlas), so the far field draws VS shapes with
Horizon's textures through the block map. That is a resource pack's job, not a mod's — and the
starter map is what makes it look like terrain rather than a void.
