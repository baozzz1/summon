#!/usr/bin/env python3
"""按 PR 改动范围决定 checks 工作流是否需要运行 Linux / macOS 任务。

非 pull_request 事件（如 push 到 main、workflow_dispatch）始终双端全量运行。
pull_request 事件通过比较 base 与 head 的 merge-base 改动列表分类：
- 仅文档/说明/技能等非构建文件：两边跳过重型构建（前置 changes job 仍跑隐私扫描）。
- 仅 macOS 专属代码（menubar/ 除 Icons、macOS 签名与钥匙串脚本）：只跑 macos-15。
- 仅跨平台无条件编译的 Rust/Go/locales/dashboard，或纯 workspace 版本号升级（发版 PR）：只跑 ubuntu-latest。
- 含目标平台/架构条件编译的 Rust/Go 文件、macOS 专属或 Rust↔Swift 契约模块、tests/fixtures/、依赖变更、workflow/通用脚本或不可读/未知路径：双端都跑（fail-safe）。
"""

from __future__ import annotations

import argparse
import copy
import re
import subprocess
from pathlib import Path

try:
    import tomllib
except ImportError:  # Python < 3.11 退回保守双端
    tomllib = None

ROOT = Path(__file__).resolve().parents[1]

DOCS_EXACT = {
    'README.md',
    'README.en.md',
    'RELEASE_NOTES.md',
    'CLAUDE.md',
    'AGENTS.md',
    'LICENSE',
    '.gitignore',
    'locales/README.md',
}
DOCS_PREFIXES = ('docs/', 'assets/', 'skills/')

MACOS_ONLY_EXACT = {
    'scripts/github-release/macos-keychain.sh',
    'scripts/github-release/sign-macos.sh',
    'scripts/tests/test-macos-keychain.sh',
    'scripts/electron.entitlements.plist',
}

# 即使文件里不直接出现 target_* 条件编译，也属于 macOS 专属或 Rust↔Swift 跨语言契约的模块。
MACOS_RUST_MODULES = {
    'crates/summon/src/setup/launchd.rs',
    'crates/summon/src/setup/autostart.rs',
    'crates/summon/src/setup/menubar.rs',
    'crates/summon/src/setup/menubar_settings.rs',
    'crates/summon/src/cli/menubar_usage.rs',
    'crates/summon/src/observe/external_sessions.rs',
    'crates/summon/src/observe/fleet_snapshot.rs',
    'crates/summon/src/runtime/menubar_session.rs',
    'crates/summon/src/runtime/responsibility.rs',
    'crates/summon/tests/exec_disclaimed.rs',
    'crates/summon-core/src/config/autostart.rs',
    'crates/summon-core/src/config/menubar.rs',
    'crates/summon-core/src/observe/fleet.rs',
}

WORKSPACE_CRATES = {'summon', 'summon-core', 'summon-i18n'}
LINUX_ONLY_PREFIXES = ('locales/', 'dashboard/', 'tests/', '.config/')
LINUX_ONLY_EXACT = {'rustfmt.toml'}

# macos-15 同时是 checks.yml 唯一的 arm64 runner，平台和架构条件编译均需触发双端。
RUST_PLATFORM_CFG_RE = re.compile(r'\btarget_(?:os|arch|vendor|env|abi)\b')
GO_PLATFORM_RE = re.compile(r'\bruntime\.GO(?:OS|ARCH)\b|^\s*//\s*(?:go:build|\+build)\b', re.M)
GO_PLATFORM_FILENAME_RE = re.compile(r'_(?:darwin|linux|arm64|amd64)(?:_test)?\.go$')


def git_output(repo: Path, args: list[str]) -> str | None:
    proc = subprocess.run(
        ['git', '-C', str(repo), *args],
        capture_output=True,
        text=True,
        encoding='utf-8',
        errors='replace',
        check=False,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout


def git_show(repo: Path, rev: str, path: str) -> str | None:
    return git_output(repo, ['show', f'{rev}:{path}'])


def is_crate_version_only_toml(old_text: str | None, new_text: str | None) -> bool:
    if tomllib is None or old_text is None or new_text is None:
        return False
    try:
        old = tomllib.loads(old_text)
        new = tomllib.loads(new_text)
    except Exception:
        return False
    old_pkg = old.get('package')
    new_pkg = new.get('package')
    if not (isinstance(old_pkg, dict) and isinstance(new_pkg, dict)):
        return False
    if not (isinstance(old_pkg.get('version'), str) and isinstance(new_pkg.get('version'), str)):
        return False
    old_norm = copy.deepcopy(old)
    new_norm = copy.deepcopy(new)
    old_norm['package']['version'] = ''
    new_norm['package']['version'] = ''
    return old_norm == new_norm


def is_workspace_version_only_lock(old_text: str | None, new_text: str | None) -> bool:
    if tomllib is None or old_text is None or new_text is None:
        return False
    try:
        old = tomllib.loads(old_text)
        new = tomllib.loads(new_text)
    except Exception:
        return False

    def normalize(doc: dict) -> dict | None:
        pkgs = doc.get('package')
        if not isinstance(pkgs, list):
            return None
        norm = copy.deepcopy(doc)
        for pkg in norm['package']:
            if (
                isinstance(pkg, dict)
                and pkg.get('name') in WORKSPACE_CRATES
                and 'source' not in pkg
                and isinstance(pkg.get('version'), str)
            ):
                pkg['version'] = ''
        return norm

    old_norm = normalize(old)
    new_norm = normalize(new)
    return old_norm is not None and old_norm == new_norm


def text_matches_any(pattern: re.Pattern[str], *texts: str | None) -> bool:
    return any(t is not None and pattern.search(t) is not None for t in texts)


def classify_path(
    path: str,
    old_text: str | None = None,
    new_text: str | None = None,
) -> tuple[bool, bool, str]:
    """返回 (run_linux, run_macos, reason)。"""
    if path in DOCS_EXACT or path.startswith(DOCS_PREFIXES):
        return (False, False, 'docs/metadata')

    if path in MACOS_ONLY_EXACT:
        return (False, True, 'macos-only script')

    if path.startswith('menubar/'):
        if path.startswith('menubar/Icons/'):
            # crates/summon-core/src/config/menubar.rs 在 Linux 下也校验 SVG 图标。
            return (True, True, 'menubar icons (checked by Rust + Swift)')
        return (False, True, 'macos menubar')

    if path.startswith('tests/fixtures/'):
        # Rust 与 Swift Menu Bar 共享 tests/fixtures/*.golden.json 跨语言契约。
        return (True, True, 'shared cross-language test fixtures')

    if path in LINUX_ONLY_EXACT or path.startswith(LINUX_ONLY_PREFIXES):
        return (True, False, 'cross-platform assets/tests/config')

    if path == 'Cargo.lock':
        if is_workspace_version_only_lock(old_text, new_text):
            return (True, False, 'workspace version-only Cargo.lock bump')
        return (True, True, 'Cargo.lock dependency change')

    if re.fullmatch(r'crates/[^/]+/Cargo\.toml', path):
        if is_crate_version_only_toml(old_text, new_text):
            return (True, False, 'crate version-only Cargo.toml bump')
        return (True, True, 'crate Cargo.toml manifest change')

    if path == 'Cargo.toml':
        return (True, True, 'workspace Cargo.toml change')

    if path.startswith('crates/'):
        if path.endswith('/build.rs') or path == 'crates/build.rs':
            return (True, True, 'Rust build script')
        if path in MACOS_RUST_MODULES:
            return (True, True, 'macOS-specific or Swift-contract Rust module')
        if path.endswith('.rs'):
            if old_text is None and new_text is None:
                return (True, True, 'unreadable Rust source (fail-safe)')
            if text_matches_any(RUST_PLATFORM_CFG_RE, old_text, new_text):
                return (True, True, 'Rust file with target_* cfg')
            return (True, False, 'platform-agnostic Rust source')
        return (True, True, 'non-rs file under crates/')

    if path.startswith('sidecar/'):
        if path.endswith('/go.mod') or path.endswith('/go.sum'):
            return (True, True, 'Go module dependency change')
        if GO_PLATFORM_FILENAME_RE.search(path):
            return (True, True, 'platform-specific Go filename')
        if path.endswith('.go'):
            if old_text is None and new_text is None:
                return (True, True, 'unreadable Go source (fail-safe)')
            if text_matches_any(GO_PLATFORM_RE, old_text, new_text):
                return (True, True, 'platform-specific Go source')
            return (True, False, 'platform-agnostic Go source')
        return (True, True, 'non-go file under sidecar/')

    if path.startswith('.github/workflows/') or path.startswith('scripts/'):
        return (True, True, 'workflow or shared script')

    return (True, True, 'unclassified path (fail-safe)')


def decide_scope(
    event_name: str,
    repo: Path,
    base_sha: str | None = None,
    head_sha: str | None = None,
) -> tuple[bool, bool, list[str]]:
    if event_name != 'pull_request':
        return (True, True, [f'event={event_name}: full dual-platform checks'])

    if not base_sha or not head_sha:
        return (True, True, ['missing base/head sha: fail-safe dual-platform'])

    merge_base_out = git_output(repo, ['merge-base', base_sha, head_sha])
    if merge_base_out is None or not merge_base_out.strip():
        return (True, True, ['git merge-base failed: fail-safe dual-platform'])
    merge_base = merge_base_out.strip()

    # -z 禁用 core.quotePath 八进制转义，保证非 ASCII / 特殊字符路径原样解析。
    diff_out = git_output(repo, ['diff', '-z', '--no-renames', '--name-only', merge_base, head_sha])
    if diff_out is None:
        return (True, True, ['git diff failed: fail-safe dual-platform'])

    files = [entry for entry in diff_out.split('\0') if entry]
    if not files:
        return (False, False, ['no changed files'])

    run_linux = False
    run_macos = False
    notes: list[str] = []
    for path in files:
        need_content = (
            path == 'Cargo.lock'
            or path.endswith('/Cargo.toml')
            or (path.startswith('crates/') and path.endswith('.rs'))
            or (path.startswith('sidecar/') and path.endswith('.go'))
        )
        old_text = git_show(repo, merge_base, path) if need_content else None
        new_text = git_show(repo, head_sha, path) if need_content else None
        linux, macos, reason = classify_path(path, old_text, new_text)
        run_linux = run_linux or linux
        run_macos = run_macos or macos
        notes.append(f'{path} -> linux={linux}, macos={macos} ({reason})')

    return (run_linux, run_macos, notes)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description='Determine PR CI platform scope')
    parser.add_argument('--event', required=True)
    parser.add_argument('--base', default='')
    parser.add_argument('--head', default='')
    parser.add_argument('--repo', default=str(ROOT))
    parser.add_argument('--github-output', default='')
    args = parser.parse_args(argv)

    run_linux, run_macos, notes = decide_scope(
        args.event,
        Path(args.repo),
        args.base or None,
        args.head or None,
    )

    for note in notes:
        print(f'[ci-scope] {note}')
    linux_str = 'true' if run_linux else 'false'
    macos_str = 'true' if run_macos else 'false'
    print(f'[ci-scope] decision: run_linux={linux_str}, run_macos={macos_str}')

    if args.github_output:
        with open(args.github_output, 'a', encoding='utf-8') as fh:
            fh.write(f'run_linux={linux_str}\n')
            fh.write(f'run_macos={macos_str}\n')

    return 0


if __name__ == '__main__':
    raise SystemExit(main())
