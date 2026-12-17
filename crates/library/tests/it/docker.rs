//! A harness's layer, built by a real Docker engine onto a pinned `busybox`, as the library's
//! `image()` builds it, with the agent's image as the named context `base`: where the image holds
//! the harness, the modes of its files, that the harness runs, and that the layer is the same on
//! another base. The build fetches the pinned files and the base, and needs Docker, so the tests
//! are ignored.

#![expect(
    clippy::print_stderr,
    reason = "a test that can't remove its image says so"
)]

use std::path::Path;

use expect_test::{Expect, expect};
use test_support::{BUSYBOX, docker};

use super::file;

/// The label that marks the test's containers in the engine.
const LABEL: &str = "pumpkin.test=library";

/// An image tag that is removed when it is dropped, and so the image, which no other tag names:
/// the tag holds this process's ID, and the image's files the library's, so that no other
/// process holds the same image under a tag of its own.
struct Tagged(String);

impl Drop for Tagged {
    fn drop(&mut self) {
        let removed = docker().args(["image", "rm", &self.0]).output();
        if !removed.is_ok_and(|removed| removed.status.success()) {
            eprintln!("the test's image tag {} can't be removed", self.0);
        }
    }
}

/// Builds `dockerfile` into an image tagged `tag`, in `context`, a directory, or in none, given
/// `contexts`, each a named context's name and an image reference.
fn build(dockerfile: &str, context: Option<&Path>, contexts: &[(&str, &str)], tag: &str) -> Tagged {
    test_support::build(dockerfile, context, contexts, tag);
    Tagged(tag.to_owned())
}

/// The diff IDs of the layers of the image tagged `image`.
fn layers(image: &Tagged) -> Vec<String> {
    let inspect = [
        "image",
        "inspect",
        "--format",
        "{{json .RootFS.Layers}}",
        &image.0,
    ];
    let output = docker().args(inspect).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Builds the library's `recipe` onto `BUSYBOX`, given each of `named`, a named context's name
/// and the library's recipe of its image, runs `script` in a container of the image, and
/// compares with `expect` what it prints, and whether the recipe adds the same layers onto
/// another base.
fn check(recipe: &str, named: &[(&str, &str)], script: &str, expect: &Expect) {
    let tag = |name: &str| format!("pumpkin-tests/library-{}:{name}", std::process::id());
    // Each recipe in its directory of the library, as `image()` builds it.
    let built = |recipe: &str, contexts: &[(&str, &str)], name: &str| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library");
        let context = root.join(Path::new(recipe).parent().unwrap());
        build(&file(recipe), Some(&context), contexts, &tag(name))
    };
    let named: Vec<(&str, Tagged)> = (named.iter())
        .map(|(name, recipe)| (*name, built(recipe, &[], name)))
        .collect();
    // The build of `recipe` onto `base`, an image's tag, tagged `name`.
    let layered = |base: &str, name: &str| {
        let mut contexts = vec![("base", base)];
        contexts.extend(named.iter().map(|(name, image)| (*name, image.0.as_str())));
        built(recipe, &contexts, name)
    };
    let image = layered(BUSYBOX, "layer");
    // With no network, which a harness's files need none of.
    let run = ["run", "--rm", "--network=none", "--label", LABEL];
    let mut docker = docker();
    let output = docker.args(run).arg(&image.0).args(["sh", "-c", script]);
    let output = output.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let other = build(
        "FROM base\nRUN mkdir /other\n",
        None,
        &[("base", BUSYBOX)],
        &tag("other"),
    );
    let on_other = layered(&other.0, "layer-on-other");
    // `other` is `BUSYBOX` and one layer more: the layers the recipe adds are those past each
    // base's.
    let busybox_count = layers(&other).len() - 1;
    let same = if layers(&image)[busybox_count..] == layers(&on_other)[busybox_count + 1..] {
        "the same"
    } else {
        "another"
    };
    let shown = String::from_utf8(output.stdout).unwrap();
    let shown = format!("{}\nthe layer on another base: {same}", shown.trim_end());
    expect.assert_eq(&shown);
}

#[test]
#[ignore = "needs Docker: run cargo xtask live docker"]
fn agy_layer() {
    // agy writes its state below its home as it starts.
    let script = "cd /harness/agy-1.5.16 && find . | sort | xargs stat -c '%A %u:%g %n' \
                  && HOME=/tmp ./antigravity --version";
    check(
        "harness/agy/layer/Dockerfile",
        &[],
        script,
        &expect![[r#"
            dr-xr-xr-x 0:0 .
            -r-xr-xr-x 0:0 ./antigravity
            dr-xr-xr-x 0:0 ./lib
            -r-xr-xr-x 0:0 ./lib/ld-linux-x86-64.so.2
            -r--r--r-- 0:0 ./lib/libc.so.6
            -r--r--r-- 0:0 ./lib/libdl.so.2
            -r--r--r-- 0:0 ./lib/libm.so.6
            -r--r--r-- 0:0 ./lib/libpthread.so.0
            -r--r--r-- 0:0 ./lib/libresolv.so.2
            -r--r--r-- 0:0 ./lib/librt.so.1
            1.5.16
            the layer on another base: the same"#]],
    );
}

#[test]
#[ignore = "needs Docker: run cargo xtask live docker"]
fn codex_layer() {
    let script = "cd /harness/codex-0.172.0 && find . | sort | xargs stat -c '%A %u:%g %n' \
                  && ./bin/codex --version";
    check(
        "harness/codex/layer/Dockerfile",
        &[],
        script,
        &expect![[r#"
            dr-xr-xr-x 0:0 .
            dr-xr-xr-x 0:0 ./bin
            -r-xr-xr-x 0:0 ./bin/codex
            -r-xr-xr-x 0:0 ./bin/codex-code-mode-host
            -r--r--r-- 0:0 ./codex-package.json
            dr-xr-xr-x 0:0 ./codex-path
            -r-xr-xr-x 0:0 ./codex-path/rg
            codex-cli 0.172.0
            the layer on another base: the same"#]],
    );
}

#[test]
#[ignore = "needs Docker: run cargo xtask live docker"]
fn claude_code_layer() {
    // The libraries the loader finds for `claude`, without their tabs and their addresses, which
    // differ from run to run; `claude` run as the library's `argv` runs it; and `claude` run again
    // under the names its shell's `find` and `grep` give it, by the first line of each version.
    let script = "cd /harness/claude-code-2.1.296 && find . | sort | xargs stat -c '%A %u:%g %n' \
                  && ./lib/ld-linux-x86-64.so.2 --list ./claude \
                  | tr -d '\t' | sed 's/ (0x[0-9a-f]*)//' \
                  && /harness/claude-code-2.1.296/claude --version \
                  && (exec -a bfs /harness/claude-code-2.1.296/claude --version) | head -n 1 \
                  && (exec -a ugrep /harness/claude-code-2.1.296/claude --version) | head -n 1";
    check(
        "harness/claude_code/layer/Dockerfile",
        &[],
        script,
        &expect![[r#"
            dr-xr-xr-x 0:0 .
            -r--r--r-- 0:0 ./LICENSE.md
            -r-xr-xr-x 0:0 ./claude
            dr-xr-xr-x 0:0 ./lib
            -r-xr-xr-x 0:0 ./lib/ld-linux-x86-64.so.2
            -r--r--r-- 0:0 ./lib/libc.so.6
            -r--r--r-- 0:0 ./lib/libdl.so.2
            -r--r--r-- 0:0 ./lib/libm.so.6
            -r--r--r-- 0:0 ./lib/libpthread.so.0
            -r--r--r-- 0:0 ./lib/librt.so.1
            linux-vdso.so.1
            librt.so.1 => /harness/claude-code-2.1.296/lib/librt.so.1
            libc.so.6 => /harness/claude-code-2.1.296/lib/libc.so.6
            /harness/claude-code-2.1.296/lib/ld-linux-x86-64.so.2 => ./lib/ld-linux-x86-64.so.2
            libpthread.so.0 => /harness/claude-code-2.1.296/lib/libpthread.so.0
            libdl.so.2 => /harness/claude-code-2.1.296/lib/libdl.so.2
            libm.so.6 => /harness/claude-code-2.1.296/lib/libm.so.6
            2.1.296 (Claude Code)
            bfs 4.1.1
            ugrep 7.8.4 x86_64-pc-linux-gnu +sse2; -P:pcre2jit; -z:zlib,bzip2,zstd,brotli,7z,tar/pax/cpio/zip
            the layer on another base: the same"#]],
    );
}
