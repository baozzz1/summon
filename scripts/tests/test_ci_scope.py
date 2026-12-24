"""PR CI 范围分类器（scripts/ci_scope.py）单元测试。

    python3 scripts/tests/test_ci_scope.py
"""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'scripts'))

import ci_scope  # noqa: E402


def git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ['git', '-C', str(repo), *args],
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


class ClassifyPathTests(unittest.TestCase):
    def test_docs_and_metadata_skip_both_platforms(self):
        for path in (
            'README.md',
            'README.en.md',
            'RELEASE_NOTES.md',
            'CLAUDE.md',
            'AGENTS.md',
            'LICENSE',
            '.gitignore',
            'locales/README.md',
            'docs/design.md',
            'assets/demo.gif',
            'skills/demo/SKILL.md',
        ):
            linux, macos, _ = ci_scope.classify_path(path)
            self.assertEqual((linux, macos), (False, False), path)

    def test_menubar_runs_macos_only_except_icons(self):
        for path in (
            'menubar/Package.swift',
            'menubar/Sources/SummonMenuBar/MenuBarController.swift',
            'menubar/Tests/SummonMenuBarTests/DaemonActionTests.swift',
        ):
            linux, macos, _ = ci_scope.classify_path(path)
            self.assertEqual((linux, macos), (False, True), path)

        linux, macos, _ = ci_scope.classify_path('menubar/Icons/summon-claw.svg')
        self.assertEqual((linux, macos), (True, True))

    def test_macos_only_scripts_run_macos_only(self):
        for path in (
            'scripts/github-release/macos-keychain.sh',
            'scripts/github-release/sign-macos.sh',
            'scripts/tests/test-macos-keychain.sh',
            'scripts/electron.entitlements.plist',
        ):
            linux, macos, _ = ci_scope.classify_path(path)
            self.assertEqual((linux, macos), (False, True), path)

    def test_cross_platform_assets_and_rust_run_linux_only(self):
        for path in (
            'locales/assets/zh-CN/messaging.default.yaml',
            'locales/rust/zh-CN.json',
            'dashboard/src/api/fixtures/config.get.json',
            'tests/remote_tools_e2e.py',
            'rustfmt.toml',
            '.config/nextest.toml',
        ):
            linux, macos, _ = ci_scope.classify_path(path)
            self.assertEqual((linux, macos), (True, False), path)

        linux, macos, _ = ci_scope.classify_path(
            'crates/summon-core/src/driver/capabilities.rs',
            old_text='pub fn foo() -> bool { true }\n',
            new_text='pub fn foo() -> bool { false }\n',
        )
        self.assertEqual((linux, macos), (True, False))

    def test_rust_with_target_os_or_macos_module_or_build_rs_runs_both(self):
        linux, macos, _ = ci_scope.classify_path(
            'crates/summon/src/foo.rs',
            old_text='fn f() {}\n',
            new_text='#[cfg(target_os = "macos")]\nfn f() {}\n',
        )
        self.assertEqual((linux, macos), (True, True))

        linux, macos, _ = ci_scope.classify_path(
            'crates/summon/src/foo.rs',
            old_text='if cfg!(target_os = "linux") {}\n',
            new_text='fn f() {}\n',
        )
        self.assertEqual((linux, macos), (True, True))

        for path in (
            'crates/summon/src/setup/launchd.rs',
            'crates/summon/src/setup/menubar_settings.rs',
            'crates/summon/build.rs',
        ):
            linux, macos, _ = ci_scope.classify_path(path, 'fn x() {}', 'fn x() {}')
            self.assertEqual((linux, macos), (True, True), path)

    def test_cargo_version_only_vs_dependency_change(self):
        old_toml = '[package]\nname = "summon"\nversion = "0.7.25"\n\n[dependencies]\nanyhow = "1"\n'
        new_toml_ver = '[package]\nname = "summon"\nversion = "0.7.26"\n\n[dependencies]\nanyhow = "1"\n'
        new_toml_dep = '[package]\nname = "summon"\nversion = "0.7.26"\n\n[dependencies]\nanyhow = "1.0.99"\n'

        self.assertEqual(
            ci_scope.classify_path('crates/summon/Cargo.toml', old_toml, new_toml_ver)[:2],
            (True, False),
        )
        self.assertEqual(
            ci_scope.classify_path('crates/summon/Cargo.toml', old_toml, new_toml_dep)[:2],
            (True, True),
        )

        old_lock = (
            'version = 4\n\n'
            '[[package]]\nname = "summon"\nversion = "0.7.25"\n\n'
            '[[package]]\nname = "anyhow"\nversion = "1.0.90"\nsource = "registry+https://example"\n'
        )
        new_lock_ver = old_lock.replace('0.7.25', '0.7.26')
        new_lock_dep = old_lock.replace('1.0.90', '1.0.91')

        self.assertEqual(
            ci_scope.classify_path('Cargo.lock', old_lock, new_lock_ver)[:2],
            (True, False),
        )
        self.assertEqual(
            ci_scope.classify_path('Cargo.lock', old_lock, new_lock_dep)[:2],
            (True, True),
        )

    def test_sidecar_go_classification(self):
        self.assertEqual(
            ci_scope.classify_path(
                'sidecar/feishu-connector/main.go',
                'package main\nfunc f() {}\n',
                'package main\nfunc f() { _ = 1 }\n',
            )[:2],
            (True, False),
        )
        self.assertEqual(
            ci_scope.classify_path(
                'sidecar/feishu-connector/main.go',
                'package main\n',
                'package main\nimport "runtime"\nvar _ = runtime.GOOS\n',
            )[:2],
            (True, True),
        )
        self.assertEqual(
            ci_scope.classify_path('sidecar/feishu-connector/foo_darwin.go', '', '')[:2],
            (True, True),
        )
        self.assertEqual(
            ci_scope.classify_path('sidecar/feishu-connector/go.mod')[:2],
            (True, True),
        )

    def test_workflows_shared_scripts_and_unknown_paths_fail_safe_both(self):
        for path in (
            '.github/workflows/checks.yml',
            'scripts/install.sh',
            'scripts/github-release/package.sh',
            'Cargo.toml',
            'some-new-top-level-file.txt',
        ):
            self.assertEqual(ci_scope.classify_path(path)[:2], (True, True), path)


class DecideScopeGitTests(unittest.TestCase):
    def test_non_pr_events_always_run_both(self):
        for event in ('push', 'workflow_dispatch', 'schedule'):
            linux, macos, _ = ci_scope.decide_scope(event, ROOT)
            self.assertEqual((linux, macos), (True, True), event)

    def test_missing_shas_fail_safe_both(self):
        linux, macos, _ = ci_scope.decide_scope('pull_request', ROOT, None, None)
        self.assertEqual((linux, macos), (True, True))

    def test_merge_base_diff_ignores_unrelated_main_commits(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            git(repo, 'init', '-b', 'main')
            git(repo, 'config', 'user.email', 'test@example.com')
            git(repo, 'config', 'user.name', 'Test')

            (repo / 'crates/summon').mkdir(parents=True)
            (repo / 'menubar/Sources').mkdir(parents=True)
            (repo / 'crates/summon/Cargo.toml').write_text(
                '[package]\nname = "summon"\nversion = "0.7.25"\n', encoding='utf-8'
            )
            (repo / 'Cargo.lock').write_text(
                'version = 4\n\n[[package]]\nname = "summon"\nversion = "0.7.25"\n',
                encoding='utf-8',
            )
            (repo / 'RELEASE_NOTES.md').write_text('# Notes\n', encoding='utf-8')
            (repo / 'menubar/Sources/App.swift').write_text('let a = 1\n', encoding='utf-8')
            git(repo, 'add', '.')
            git(repo, 'commit', '-m', 'init')

            # PR 1: release PR (version-only bump + RELEASE_NOTES)
            git(repo, 'checkout', '-b', 'release-pr')
            (repo / 'crates/summon/Cargo.toml').write_text(
                '[package]\nname = "summon"\nversion = "0.7.26"\n', encoding='utf-8'
            )
            (repo / 'Cargo.lock').write_text(
                'version = 4\n\n[[package]]\nname = "summon"\nversion = "0.7.26"\n',
                encoding='utf-8',
            )
            (repo / 'RELEASE_NOTES.md').write_text('# Notes\n## 0.7.26\n', encoding='utf-8')
            git(repo, 'add', '.')
            git(repo, 'commit', '-m', 'release 0.7.26')
            pr_head = git(repo, 'rev-parse', 'HEAD')

            # Advance main with an unrelated macOS change after PR branched
            git(repo, 'checkout', 'main')
            (repo / 'menubar/Sources/App.swift').write_text('let a = 2\n', encoding='utf-8')
            git(repo, 'add', '.')
            git(repo, 'commit', '-m', 'unrelated main macos edit')
            main_head = git(repo, 'rev-parse', 'HEAD')

            linux, macos, _ = ci_scope.decide_scope('pull_request', repo, main_head, pr_head)
            self.assertEqual((linux, macos), (True, False))

            # PR 2: pure menubar PR -> macOS only
            git(repo, 'checkout', '-b', 'menubar-pr', main_head)
            (repo / 'menubar/Sources/App.swift').write_text('let a = 3\n', encoding='utf-8')
            git(repo, 'add', '.')
            git(repo, 'commit', '-m', 'menubar change')
            mb_head = git(repo, 'rev-parse', 'HEAD')
            linux, macos, _ = ci_scope.decide_scope('pull_request', repo, main_head, mb_head)
            self.assertEqual((linux, macos), (False, True))

            # PR 3: docs-only PR -> skip both
            git(repo, 'checkout', '-b', 'docs-pr', main_head)
            (repo / 'RELEASE_NOTES.md').write_text('# Notes\ntypo\n', encoding='utf-8')
            git(repo, 'add', '.')
            git(repo, 'commit', '-m', 'docs edit')
            docs_head = git(repo, 'rev-parse', 'HEAD')
            linux, macos, _ = ci_scope.decide_scope('pull_request', repo, main_head, docs_head)
            self.assertEqual((linux, macos), (False, False))


if __name__ == '__main__':
    unittest.main()
