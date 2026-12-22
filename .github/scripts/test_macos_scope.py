from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "macos_scope.py"
spec = importlib.util.spec_from_file_location("macos_scope", SCRIPT)
assert spec is not None and spec.loader is not None
macos_scope = importlib.util.module_from_spec(spec)
sys.modules["macos_scope"] = macos_scope
spec.loader.exec_module(macos_scope)


def git(cwd: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=cwd, capture_output=True, text=True, check=True
    ).stdout.strip()


class TestMacosScope(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self._tmp.name)
        git(self.repo, "init", "-q")
        git(self.repo, "config", "user.name", "Test")
        git(self.repo, "config", "user.email", "test@example.com")
        git(self.repo, "config", "commit.gpgsign", "false")
        self.write("crates/opendyv-protocol/src/lib.rs", "pub fn parse() {}\n")
        self.write(
            "crates/opendyv-platform/src/input.rs",
            '#[cfg(target_os = "macos")]\npub fn inject() {}\n',
        )
        self.write(
            "crates/opendyv-app/src/update/apply.rs",
            "#[cfg(unix)]\npub fn replace() {}\n",
        )
        self.write("crates/opendyv-app/Cargo.toml", "[package]\nname = \"opendyv\"\n")
        self.write("crates/opendyv-app/build.rs", "fn main() {}\n")
        self.write("docs/src/platforms.md", "# Platforms\n")
        self.write(".github/workflows/ci.yml", "name: ci\n")
        self.write(".github/workflows/pages.yml", "name: pages\n")
        self.write(".github/workflows/release.yml", "name: release\n")
        self.commit()
        self.base = git(self.repo, "rev-parse", "HEAD")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write(self, path: str, text: str) -> None:
        target = self.repo / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")

    def commit(self) -> None:
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "-q", "-m", "change")

    def scope(self) -> bool:
        ok, _ = macos_scope.needs_macos(self.base, "HEAD", self.repo)
        return ok

    def test_change_with_nothing_for_macos_skips_it(self) -> None:
        self.write("crates/opendyv-protocol/src/lib.rs", "pub fn parse() { todo!() }\n")
        self.write("crates/opendyv-app/Cargo.toml", "[package]\nname = \"opendyv\"\nversion = \"1.0.0\"\n")
        self.write("docs/src/platforms.md", "# Platforms\n\nUnix sockets carry the bus.\n")
        self.write(
            "crates/opendyv-transceiver/src/lib.rs",
            "#[cfg(test)]\nmod tests {\n    const SOCKET: &str = \"unix\";\n}\n",
        )
        self.write(".github/workflows/pages.yml", "name: pages\non: push\n")
        self.commit()
        self.assertFalse(self.scope())

    def test_platform_branching_file_needs_macos(self) -> None:
        self.write(
            "crates/opendyv-platform/src/input.rs",
            '#[cfg(target_os = "macos")]\npub fn inject() { todo!() }\n',
        )
        self.commit()
        self.assertTrue(self.scope())

    def test_new_platform_branch_needs_macos(self) -> None:
        self.write(
            "crates/opendyv-protocol/src/lib.rs",
            'pub fn parse() { if cfg!(target_os = "linux") {} }\n',
        )
        self.commit()
        self.assertTrue(self.scope())

    def test_removing_the_last_platform_branch_needs_macos(self) -> None:
        self.write("crates/opendyv-platform/src/input.rs", "pub fn inject() {}\n")
        self.commit()
        self.assertTrue(self.scope())

    def test_unix_only_code_needs_macos(self) -> None:
        self.write("crates/opendyv-app/src/update/apply.rs", "#[cfg(unix)]\npub fn replace() { todo!() }\n")
        self.commit()
        self.assertTrue(self.scope())

    def test_new_unix_branch_needs_macos(self) -> None:
        self.write(
            "crates/opendyv-protocol/src/lib.rs",
            "#[cfg(not(unix))]\npub fn parse() {}\n",
        )
        self.commit()
        self.assertTrue(self.scope())

    def test_multiline_unix_cfg_needs_macos(self) -> None:
        self.write(
            "crates/opendyv-protocol/src/lib.rs",
            "#[cfg(any(\n    unix,\n    windows,\n))]\npub fn parse() {}\n",
        )
        self.commit()
        self.assertTrue(self.scope())

    def test_architecture_branch_needs_macos(self) -> None:
        self.write(
            "crates/opendyv-protocol/src/lib.rs",
            '#[cfg(target_arch = "aarch64")]\npub fn parse() {}\n',
        )
        self.commit()
        self.assertTrue(self.scope())

    def test_architecture_constant_needs_macos(self) -> None:
        self.write(
            "crates/opendyv-protocol/src/lib.rs",
            "pub fn parse() -> &'static str { std::env::consts::ARCH }\n",
        )
        self.commit()
        self.assertTrue(self.scope())

    def test_unix_dependency_table_needs_macos(self) -> None:
        self.write(
            "crates/opendyv-app/Cargo.toml",
            "[package]\nname = \"opendyv\"\n\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
        )
        self.commit()
        self.assertTrue(self.scope())

    def test_build_script_needs_macos(self) -> None:
        self.write("crates/opendyv-app/build.rs", "fn main() { println!(); }\n")
        self.commit()
        self.assertTrue(self.scope())

    def test_ci_workflow_needs_macos(self) -> None:
        self.write(".github/workflows/ci.yml", "name: ci\non: push\n")
        self.commit()
        self.assertTrue(self.scope())

    def test_release_workflow_needs_macos(self) -> None:
        for path in ("workflows/release.yml", "workflows/release-build.yml", "scripts/release_targets.py"):
            with self.subTest(path):
                git(self.repo, "reset", "-q", "--hard", self.base)
                self.write(f".github/{path}", "changed\n")
                self.commit()
                self.assertTrue(self.scope())

    def test_toolchain_install_needs_macos(self) -> None:
        for path in (".github/actions/install-rust/action.yml", ".github/scripts/retry.sh"):
            with self.subTest(path):
                git(self.repo, "reset", "-q", "--hard", self.base)
                self.write(path, "changed\n")
                self.commit()
                self.assertTrue(self.scope())

    def test_macos_named_file_needs_macos(self) -> None:
        self.write("packaging/macos/Info.plist", "<plist/>\n")
        self.commit()
        self.assertTrue(self.scope())

    def test_bad_base_fails_toward_macos(self) -> None:
        ok, _ = macos_scope.needs_macos("0" * 40, "HEAD", self.repo)
        self.assertTrue(ok)

    def test_cli_prints_the_answer(self) -> None:
        self.write("crates/opendyv-protocol/src/lib.rs", "pub fn parse() { todo!() }\n")
        self.commit()
        run = subprocess.run(
            [sys.executable, str(SCRIPT), self.base],
            cwd=self.repo,
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(run.stdout, "false\n")


if __name__ == "__main__":
    unittest.main()
