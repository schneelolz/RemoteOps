#!/usr/bin/env python3
"""Run real installer scripts with an isolated fake setup helper.

No Relay, credential store or user configuration is used. On Linux the macOS
platform check is stubbed; native CI runs retain the actual platform check.
The fake's native executable exercises PowerShell 5.1 stdin/path quoting and
proxies Codex editing to the real MCP binary. Only network/credentials are fake.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import subprocess
import tempfile
import time
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
with (ROOT / "apps/remoteops-controller-mcp/Cargo.toml").open("rb") as manifest:
    VERSION = tomllib.load(manifest)["package"]["version"]
with (ROOT / "apps/remoteops-credential-prompt/Cargo.toml").open("rb") as manifest:
    PROMPT_VERSION = tomllib.load(manifest)["package"]["version"]
DUMMY_GRANT = "installer-test-only-not-a-real-grant-0000000000000000"
SETUP = json.dumps({"version": 1, "grant": DUMMY_GRANT, "fixture_label": "測試"}, ensure_ascii=False)
# The fake deliberately writes only nonsecret outputs. Credential logic belongs
# to the Rust helper's own tests, not another implementation in installers.
HELPER_SOURCE = r'''
use std::{env, fs, io::{self, Read, Write}, path::Path};
fn close_stdin_for_fault_fixture() {
    #[cfg(unix)]
    unsafe {
        extern "C" { fn close(fd: i32) -> i32; }
        assert_eq!(close(0), 0);
    }
    #[cfg(windows)]
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetStdHandle(kind: u32) -> *mut std::ffi::c_void;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            fn GetFileType(handle: *mut std::ffi::c_void) -> u32;
        }
        extern "C" { fn _get_osfhandle(fd: i32) -> isize; }
        let handle = GetStdHandle((-10_i32) as u32);
        let crt_same = _get_osfhandle(0) == handle as isize;
        let pipe = GetFileType(handle) == 3;
        let closed = CloseHandle(handle) != 0;
        fs::write(env::var("INSTALLER_TEST_STDIN_DIAGNOSTIC").unwrap(),
            format!("{{\"crt_same\":{crt_same},\"pipe\":{pipe},\"closed\":{closed}}}")).unwrap();
        assert!(closed);
    }
}
fn main() {
    let args: Vec<String> = env::args().collect();
    if let Ok(forbidden) = env::var("INSTALLER_TEST_FORBIDDEN_EXECUTABLE") {
        if Path::new(&args[0]) == Path::new(&forbidden) {
            fs::write(env::var("INSTALLER_TEST_FORBIDDEN_MARKER").unwrap(), "unexpected execution").unwrap();
            std::process::exit(88);
        }
    }
    if let Ok(marker) = env::var("INSTALLER_TEST_EXECUTION_MARKER") {
        fs::write(marker, "fixture executable started").unwrap();
    }
    if args.iter().any(|a| a == "--version") {
        if args[0].contains("credential-prompt") {
            println!("remoteops-credential-prompt {}", env::var("INSTALLER_TEST_PROMPT_VERSION")
                .unwrap_or_else(|_| "@PROMPT_VERSION@".to_owned()));
        } else { println!("remoteops-controller-mcp {}", env::var("INSTALLER_TEST_MCP_VERSION")
            .unwrap_or_else(|_| "@MCP_VERSION@".to_owned())); }
        return;
    }
    let mut log = fs::OpenOptions::new().create(true).append(true)
        .open(env::var("INSTALLER_TEST_CALLS").unwrap()).unwrap();
    writeln!(log, "{}", args[1..].join("\t")).unwrap();
    if args.iter().any(|a| a == "--validate-codex" || a == "--configure-codex" || a == "--unconfigure-codex" || a == "--inspect-codex" || a == "--update-codex-command") {
        let status = std::process::Command::new(env::var("INSTALLER_TEST_CODEX_HELPER").unwrap())
            .args(&args[1..]).status().unwrap();
        std::process::exit(status.code().unwrap_or(1));
    }
    if args.iter().any(|a| a == "--check-tool-schemas") {
        if env::var_os("INSTALLER_TEST_SCHEMA_FAILURE").is_some() { std::process::exit(7); }
        let status = std::process::Command::new(env::var("INSTALLER_TEST_CODEX_HELPER").unwrap())
            .arg("--check-tool-schemas").status().unwrap();
        std::process::exit(status.code().unwrap_or(1));
    }
    if args.iter().any(|a| a == "--check-credential" || a == "--remove-credential") { return; }
    assert!(args.iter().any(|a| a == "--setup-stdin"));
    if let Ok(marker) = env::var("INSTALLER_TEST_BROKEN_STDIN_PID") {
        fs::write(marker, std::process::id().to_string()).unwrap();
        if env::var_os("INSTALLER_TEST_KEEP_STDIN_OPEN").is_none() {
            close_stdin_for_fault_fixture();
        }
        // Installer cleanup must terminate this child after transfer failure
        // or a bounded preview timeout (Framework can swallow ERROR_NO_DATA).
        // Stay alive past the harness timeout, but bound inherited-pipe lifetime
        // if a failing outer shell is killed before it can clean up its child.
        std::thread::sleep(std::time::Duration::from_secs(60));
        std::process::exit(89);
    }
    let mut input = String::new();
    io::stdin().read_to_string(&mut input).unwrap();
    let expected = fs::read_to_string(env::var("INSTALLER_TEST_EXPECTED").unwrap()).unwrap();
    if input.trim() != expected.trim() || input.trim() == "invalid" {
        eprintln!("invalid setup input (redacted; utf8_bom={}, expected_bytes={}, actual_bytes={})",
            input.starts_with('\u{feff}'), expected.trim().len(), input.trim().len());
        std::process::exit(2);
    }
    if args.iter().any(|a| a == "--setup-preview") {
        println!("{{\"relay\":\"relay.example.com:7443\",\"server_name\":\"relay.example.com\",\"enrollment_url\":\"https://relay.example.com/controller-enrollment\",\"expires_at\":2000000000,\"uses_private_ca\":false}}");
        // Simulate a file being changed after preview: installer must enroll the
        // original in-memory snapshot rather than reread the supplied file.
        if let Ok(path) = env::var("INSTALLER_TEST_MUTATE_FILE") { fs::write(path, "invalid").unwrap(); }
        return;
    }
    assert!(args.iter().any(|a| a == "--setup-enroll"));
    let get_arg = |name: &str| &args[args.iter().position(|a| a == name).unwrap() + 1];
    let state = get_arg("--setup-state");
    if !Path::new(state).exists() { fs::write(state, "{\"credential_id\":\"11111111-1111-4111-8111-111111111111\"}").unwrap(); }
    let failure = env::var("INSTALLER_TEST_FAILURE").unwrap_or_default();
    if failure == "enroll" { eprintln!("enrollment interrupted (redacted)"); std::process::exit(3); }
    if failure == "self-check" { eprintln!("Relay self-check failed (redacted)"); std::process::exit(4); }
    fs::write(get_arg("--setup-output"), "{\"relay\":\"relay.example.com:7443\",\"server_name\":\"relay.example.com\",\"owner_id\":\"22222222-2222-4222-8222-222222222222\",\"credential_id\":\"11111111-1111-4111-8111-111111111111\",\"helper_marker\":\"preserve-generated-config\"}").unwrap();
    println!("{{\"enrolled\":true,\"relay_verified\":true}}");
}
'''


# macOS plutil -lint is a property-list validator, not a JSON validator. This
# stub intentionally refuses it even for valid JSON, matching the native CI
# failure. Extraction parses all JSON, including null-valued sibling fields.
PLUTIL_SOURCE = """#!/usr/bin/env python3
import json
import sys

if len(sys.argv) < 2 or sys.argv[1] != "-extract":
    sys.exit(1)
try:
    with open(sys.argv[-1], encoding="utf-8") as source:
        data = json.load(source)
    value = data[sys.argv[2]]
    if value is None or isinstance(value, (dict, list)):
        sys.exit(1)
    print(str(value).lower() if isinstance(value, bool) else value)
except (OSError, ValueError, KeyError, TypeError):
    sys.exit(1)
"""


def fixture_process_alive(pid):
    if os.name == "nt":
        import ctypes
        from ctypes import wintypes
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        kernel.OpenProcess.restype = wintypes.HANDLE
        kernel.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
        kernel.CloseHandle.argtypes = [wintypes.HANDLE]
        handle = kernel.OpenProcess(0x1000, False, pid)
        if not handle:
            error = ctypes.get_last_error()
            if error == 87:  # ERROR_INVALID_PARAMETER: this PID no longer exists.
                return False
            if error == 5:  # Access denied is not proof of exit.
                return True
            raise OSError(error, "Could not inspect isolated helper process")
        try:
            code = wintypes.DWORD()
            if not kernel.GetExitCodeProcess(handle, ctypes.byref(code)):
                raise OSError("Could not inspect isolated helper process")
            return code.value == 259  # STILL_ACTIVE
        finally:
            kernel.CloseHandle(handle)
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


class InstallerVersionTests(unittest.TestCase):
    targets = ("windows", "macos")

    def test_windows_sources_preserve_utf8_bom_for_powershell_51(self):
        for name in ("Install-RemoteOpsMcp.ps1", "Test-RemoteOpsMcp.ps1"):
            path = ROOT / "deploy/controller-mcp/windows" / name
            with self.subTest(script=name):
                self.assertTrue(path.read_bytes().startswith(b"\xef\xbb\xbf"))

    def test_macos_shell_variables_have_boundaries_before_non_ascii_text(self):
        for path in (ROOT / "deploy/controller-mcp/macos").glob("*.sh"):
            with self.subTest(script=path.name):
                self.assertIsNone(re.search(r"\$[A-Za-z_][A-Za-z0-9_]*[^\x00-\x7f]",
                                            path.read_text(encoding="utf-8")))

    def test_templates_match_mcp_manifest(self):
        declarations = {
            "windows/Install-RemoteOpsMcp.ps1": r"^\$mcpVersion = '([^']+)'$",
            "windows/Test-RemoteOpsMcp.ps1": r"^\$expectedMcpVersion = '([^']+)'$",
            "macos/install-remoteops-mcp.sh": r'^MCP_PACKAGE_VERSION="([^"]+)"$',
            "macos/test-remoteops-mcp.sh": r'^EXPECTED_MCP_VERSION="([^"]+)"$',
            "macos/uninstall-remoteops-mcp.sh": r'^BINARY=".*remoteops-controller-mcp-([^"]+)"$',
        }
        for relative, pattern in declarations.items():
            if relative.split("/")[0] not in self.targets:
                continue
            with self.subTest(template=relative):
                source = (ROOT / "deploy/controller-mcp" / relative).read_text(encoding="utf-8")
                self.assertEqual(re.findall(pattern, source, re.MULTILINE), [VERSION],
                                 f"{relative} must match the MCP Cargo version")

    def test_package_readmes_match_mcp_manifest(self):
        for target in self.targets:
            with self.subTest(target=target):
                source = (ROOT / "deploy/controller-mcp" / target / "README.md").read_text(encoding="utf-8")
                self.assertEqual(re.findall(r"^- 版本：`([^`]+)`$", source, re.MULTILINE), [VERSION])
                binaries = re.findall(r"remoteops-controller-mcp-(\d[^\s`]*?)(?:\.exe)?(?=\s|`|$)", source)
                self.assertTrue(binaries, "README must include the installed versioned executable")
                self.assertEqual(set(binaries), {VERSION})


class InstallerTests(unittest.TestCase):
    target: str
    powershell: str
    fixture_root: Path
    binary: Path
    real_helper: Path

    @classmethod
    def setUpClass(cls):
        cls.fixture = tempfile.TemporaryDirectory(prefix="remoteops-installer-tests-")
        cls.fixture_root = Path(cls.fixture.name)
        source = cls.fixture_root / "helper.rs"
        source.write_text(
            HELPER_SOURCE.replace("@MCP_VERSION@", VERSION).replace("@PROMPT_VERSION@", PROMPT_VERSION),
            encoding="utf-8",
        )
        cls.binary = cls.fixture_root / ("helper.exe" if os.name == "nt" else "helper")
        subprocess.run(["rustc", "--edition", "2021", str(source), "-o", str(cls.binary)], check=True)

    @classmethod
    def tearDownClass(cls):
        cls.fixture.cleanup()

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="installer spaces & Unicode-", dir=self.fixture_root)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.home = self.root / "home"
        self.codex = self.home / "custom Codex 測試"
        self.codex.mkdir(parents=True)
        self.package = self.root / "package"
        shutil.copytree(ROOT / "deploy/controller-mcp" / self.target, self.package)
        suffix = ".exe" if self.target == "windows" else ""
        for name in ["remoteops-controller-mcp", "remoteops-credential-prompt"]:
            shutil.copy2(self.binary, self.package / (name + suffix))
        self.setup_file = self.root / "private setup.json"
        self.setup_file.write_text(SETUP, encoding="utf-8")
        self.expected = self.root / "expected-input"
        self.expected.write_text(SETUP, encoding="utf-8")
        self.calls = self.root / "calls"
        self.config = self.codex / "config.toml"
        self.original = ('# Keep user choices and unrelated MCP entries\n'
                         'approval_policy = "on-request"\n'
                         'model = "example"\n\n'
                         '[profiles.keep.approval_policy.granular]\n'
                         'mcp_elicitations = false\n\n'
                         '[mcp_servers.other]\ncommand = "other"\n'
                         '# trailing comment belongs to the other server\n')
        self.config.write_bytes(self.original.encode())
        self.env = os.environ.copy()
        # Do not inject PowerShell 7 module paths into Windows PowerShell 5.1.
        # Each selected shell must construct its own built-in module search path.
        for key in list(self.env):
            if key.lower() == "psmodulepath":
                self.env.pop(key)
        self.env.update(HOME=str(self.home), USERPROFILE=str(self.home), CODEX_HOME=str(self.codex),
                        INSTALLER_TEST_CALLS=str(self.calls), INSTALLER_TEST_EXPECTED=str(self.expected),
                        INSTALLER_TEST_CODEX_HELPER=str(self.real_helper))
        # Existing legacy env values must never be read, changed or registered in
        # setup mode. The real user-level store is never touched by our helper.
        self.env["REMOTEOPS_CONTROLLER_TOKEN"] = "legacy-dummy-token-must-remain-untouched"
        self.env["REMOTEOPS_CONTROLLER_OWNER_ID"] = "33333333-3333-4333-8333-333333333333"
        if self.target == "macos":
            commands = self.root / "commands"
            commands.mkdir()
            # Never touch the runner's Keychain, including uninstall's legacy cleanup.
            security = commands / "security"
            self.env["INSTALLER_TEST_SECURITY_CALLS"] = str(self.root / "security-calls")
            security.write_text('#!/bin/sh\necho "$1" >> "$INSTALLER_TEST_SECURITY_CALLS"\n[ "$1" = delete-generic-password ]\n')
            security.chmod(0o755)
            if platform.system() != "Darwin":
                uname = commands / "uname"
                uname.write_text('#!/bin/sh\ncase "$1" in -s) echo Darwin;; -m) echo arm64;; *) exit 1;; esac\n')
                uname.chmod(0o755)
                plutil = commands / "plutil"
                plutil.write_text(PLUTIL_SOURCE)
                plutil.chmod(0o755)
            self.env["PATH"] = str(commands) + os.pathsep + self.env["PATH"]

    def run_installer(self, *, stdin=False, code=False, confirm=True, input_content=None, extra=(), console_encoding=None, setup=True):
        if self.target == "windows":
            command = [self.powershell, "-NoProfile", "-NonInteractive" if confirm else "-NoLogo",
                       "-ExecutionPolicy", "Bypass", "-File", str(self.package / "Install-RemoteOpsMcp.ps1")]
            if setup:
                command += ["-SetupStdin"] if stdin else ["-SetupFile", str(self.setup_file)]
            if confirm and setup:
                command.append("-ConfirmEnrollment")
            if code:
                # Secure Read-Host needs a real terminal on Windows. This scope
                # mock asserts -AsSecureString, without putting grant in argv.
                self.env["INSTALLER_TEST_SCRIPT"] = str(self.package / "Install-RemoteOpsMcp.ps1")
                wrapper = ("$ErrorActionPreference = 'Stop'; function Read-Host { param($Prompt, [switch]$AsSecureString); "
                           "if (-not $AsSecureString) { throw 'Expected secure setup prompt' }; "
                           "$secure = [Security.SecureString]::new(); "
                           "foreach ($character in ([IO.File]::ReadAllText($env:INSTALLER_TEST_EXPECTED)).ToCharArray()) { $secure.AppendChar($character) }; "
                           "$secure.MakeReadOnly(); return $secure }; "
                           "& $env:INSTALLER_TEST_SCRIPT -SetupCode -ConfirmEnrollment")
                command = [self.powershell, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", wrapper]
            if console_encoding is not None:
                self.env["INSTALLER_TEST_SCRIPT"] = str(self.package / "Install-RemoteOpsMcp.ps1")
                self.env["INSTALLER_TEST_SETUP_FILE"] = str(self.setup_file)
                encoding = "[Text.UTF8Encoding]::new($true)" if console_encoding == "utf8-bom" else "[Text.Encoding]::GetEncoding(437)"
                source_args = "-SetupStdin" if stdin else "-SetupFile $env:INSTALLER_TEST_SETUP_FILE"
                wrapper = ("$ErrorActionPreference = 'Stop'; [Console]::InputEncoding = " + encoding + "; "
                           "$before = [Console]::InputEncoding; "
                           "& $env:INSTALLER_TEST_SCRIPT " + source_args + " -ConfirmEnrollment; "
                           "if ([Console]::InputEncoding.CodePage -ne $before.CodePage -or "
                           "[Console]::InputEncoding.GetPreamble().Length -ne $before.GetPreamble().Length) { "
                           "throw 'Installer changed host console encoding' }")
                command = [self.powershell, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", wrapper]
        else:
            command = ["bash", str(self.package / "install-remoteops-mcp.sh")]
            if setup:
                command += ["--setup-code"] if code else (["--setup-stdin"] if stdin else ["--setup-file", str(self.setup_file)])
            if confirm and setup:
                command.append("--confirm-enrollment")
        result = subprocess.run(command + list(extra), input=input_content if input_content is not None else (SETUP if stdin else ""),
                                capture_output=True, text=True, encoding="utf-8", errors="replace", env=self.env, timeout=30)
        self.assertNotIn(DUMMY_GRANT, result.stdout + result.stderr)
        if self.calls.exists():
            self.assertNotIn(DUMMY_GRANT, self.calls.read_text())
        for path in self.codex.rglob("*"):
            if path.is_file():
                self.assertNotIn(DUMMY_GRANT.encode(), path.read_bytes(), str(path))
        return result

    def assert_success(self, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("https://relay.example.com/controller-enrollment", result.stdout)
        config = self.config.read_text()
        self.assertTrue(config.startswith(self.original), config)
        self.assertEqual(config.count("[mcp_servers.remoteops]"), 1)
        self.assertNotIn("env_vars", config)
        self.assertNotIn("launch-remoteops", config)
        self.assertNotIn("--legacy-env", self.calls.read_text())
        self.assertFalse((self.root / "security-calls").exists())
        connection = json.loads((self.codex / "remoteops/controller-config.json").read_text())
        self.assertEqual(connection["helper_marker"], "preserve-generated-config")
        self.assertIn("credential_id", connection)
        for path, content in getattr(self, "skill_sentinels", {}).items():
            self.assertEqual(path.read_bytes(), content, "MCP installation changed an independent Skill")
        if not getattr(self, "skill_sentinels", {}):
            self.assertFalse((self.codex / "skills").exists(), "MCP installation unexpectedly installed a Skill")
            self.assertFalse((self.home / ".agents/skills").exists())
        calls = self.calls.read_text()
        self.assertLess(calls.index("--validate-codex"), calls.index("--setup-preview"))
        self.assertLess(calls.index("--setup-preview"), calls.index("--setup-enroll"))
        self.assertLess(calls.index("--setup-enroll"), calls.index("--configure-codex"))

    def test_file_install_and_repeat_preserve_config(self):
        self.assert_success(self.run_installer())
        installed_config = self.config.read_bytes()
        self.assert_success(self.run_installer())
        self.assertEqual(self.config.read_bytes(), installed_config)
        backups = list(self.codex.glob("config.toml.remoteops-*.bak"))
        self.assertEqual(len(backups), 1)
        self.assertEqual(backups[0].read_bytes(), self.original.encode())

    def seed_independent_skill(self):
        self.skill_sentinels = {}
        for directory in [self.codex / "skills/remoteops", self.home / ".agents/skills/remoteops"]:
            directory.mkdir(parents=True)
            for name, content in {"SKILL.md": b"local independent Skill instruction, preserve exactly\n",
                                  "skill.json": b'{"name":"remoteops","version":"99.0.0"}\n'}.items():
                path = directory / name
                path.write_bytes(content)
                self.skill_sentinels[path] = content

    def test_mcp_install_and_verification_work_without_skill_package(self):
        bundled = self.package / "skills"
        if bundled.exists():
            shutil.rmtree(bundled)
        self.assert_success(self.run_installer())
        self.assert_verifier_success()

    def test_mcp_install_preserves_newer_independent_skill(self):
        self.seed_independent_skill()
        self.assert_success(self.run_installer())
        self.assert_verifier_success()
        for path, content in self.skill_sentinels.items():
            self.assertEqual(path.read_bytes(), content)

    def test_windows_upgrade_preserves_independent_skill(self):
        if self.target != "windows":
            self.skipTest("Windows existing-installation upgrade")
        self.seed_independent_skill()
        self.assert_success(self.run_installer())
        result = self.run_installer(setup=False, extra=["-UpgradeExisting"])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for path, content in self.skill_sentinels.items():
            self.assertEqual(path.read_bytes(), content)

    def test_windows_upgrade_isolates_changed_package_without_overwriting_old_files(self):
        if self.target != "windows":
            self.skipTest("Windows existing-installation upgrade")
        self.assert_success(self.run_installer())
        result = self.run_installer(setup=False, extra=["-UpgradeExisting"])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        before = tomllib.loads(self.config.read_text(encoding="utf-8"))["mcp_servers"]["remoteops"]["command"]
        previous_readme = (Path(before).parent / "README.md").read_bytes()
        readme = self.package / "README.md"
        readme.write_bytes(readme.read_bytes() + b"\nNew independent documentation revision\n")
        result = self.run_installer(setup=False, extra=["-UpgradeExisting"])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        after = tomllib.loads(self.config.read_text(encoding="utf-8"))["mcp_servers"]["remoteops"]["command"]
        self.assertNotEqual(Path(before).parent, Path(after).parent)
        self.assertEqual(Path(before).read_bytes(), Path(after).read_bytes())
        self.assertEqual((Path(before).parent / "README.md").read_bytes(), previous_readme)
        self.assertEqual((Path(after).parent / "README.md").read_bytes(), readme.read_bytes())

    def test_windows_upgrade_preserves_identity_config_and_only_changes_command(self):
        if self.target != "windows":
            self.skipTest("Windows existing-installation upgrade")
        self.assert_success(self.run_installer())
        original = self.config.read_text(encoding="utf-8")
        original = original.replace('"agent-controlled"', '"readonly"').replace("tool_timeout_sec = 360", "tool_timeout_sec = 987")
        original += "\n[mcp_servers.remoteops.tools.extra]\napproval_mode = 'prompt'\n"
        self.config.write_text(original, encoding="utf-8", newline="")
        connection_path = self.codex / "remoteops/controller-config.json"
        connection = connection_path.read_bytes()
        checkpoint_path = self.codex / "remoteops/setup-state.json"
        checkpoint = checkpoint_path.read_bytes()
        self.calls.unlink()
        result = self.run_installer(setup=False, extra=["-UpgradeExisting"])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        before_document = tomllib.loads(original)
        after_bytes = self.config.read_bytes()
        after_document = tomllib.loads(after_bytes.decode("utf-8"))
        before = before_document["mcp_servers"]["remoteops"]["command"]
        after = after_document["mcp_servers"]["remoteops"]["command"]
        self.assertRegex(Path(after).parent.name, rf"^protocol20-{re.escape(VERSION)}-" r"[0-9a-f]{12}-[0-9a-f]{12}$")
        after_document["mcp_servers"]["remoteops"]["command"] = before
        self.assertEqual(after_document, before_document)
        def mask_command_line(content, expected_command):
            lines = content.splitlines(keepends=True)
            selected = []
            for index, line in enumerate(lines):
                if not line.startswith(b"command = "):
                    continue
                if tomllib.loads(line.decode("utf-8"))["command"] == expected_command:
                    selected.append(index)
            self.assertEqual(len(selected), 1)
            lines[selected[0]] = b"command = <only permitted change>\n"
            return b"".join(lines)
        self.assertEqual(mask_command_line(after_bytes, after),
                         mask_command_line(original.encode("utf-8"), before))
        self.assertEqual(connection_path.read_bytes(), connection)
        self.assertEqual(checkpoint_path.read_bytes(), checkpoint)
        self.assertTrue(Path(before).exists())
        self.assertTrue((Path(after).parent / "remoteops-credential-prompt.exe").exists())
        calls = self.calls.read_text()
        self.assertIn("--update-codex-command", calls)
        self.assertNotIn("--setup-", calls)
        self.assertNotIn("--configure-codex", calls)
        self.assertEqual(self.run_installer(setup=False, extra=["-UpgradeExisting"]).returncode, 0)

    def test_windows_upgrade_rejects_mixed_setup_and_command_mode(self):
        if self.target != "windows":
            self.skipTest("Windows existing-installation upgrade")
        for setup, extra in [(True, ["-UpgradeExisting"]), (False, ["-UpgradeExisting", "-CommandMode", "full-access"])]:
            result = self.run_installer(setup=setup, extra=extra)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(self.calls.exists())
            self.assertEqual(self.config.read_bytes(), self.original.encode())

    def test_fresh_codex_home(self):
        self.original = ""
        self.config.unlink()
        self.codex.rmdir()
        self.assert_success(self.run_installer())
        self.assertNotIn("approval_policy", self.config.read_text())

    def test_stdin_install(self):
        self.assert_success(self.run_installer(stdin=True))

    def test_windows_console_encodings_do_not_change_setup_bytes(self):
        if self.target != "windows":
            self.skipTest("Windows/.NET Framework stdin encoding regression")
        for encoding in ["utf8-bom", "oem"]:
            for stdin in [False, True]:
                with self.subTest(encoding=encoding, stdin=stdin):
                    self.assert_success(self.run_installer(stdin=stdin, console_encoding=encoding))

    def assert_stalled_helper_cleanup(self, *, close_reader):
        if self.target != "windows":
            self.skipTest("Windows process-helper cleanup regression")
        marker = self.root / "fault-helper.pid"
        diagnostic = self.root / "fault-helper-stdin.json"
        phase = self.root / "fault-helper-phase"
        self.env["INSTALLER_TEST_BROKEN_STDIN_PID"] = str(marker)
        self.env["INSTALLER_TEST_STDIN_DIAGNOSTIC"] = str(diagnostic)
        if not close_reader:
            self.env["INSTALLER_TEST_KEEP_STDIN_OPEN"] = "1"
        # Observe the phase in this isolated script copy without adding a
        # production environment hook or logging setup material.
        self.env["INSTALLER_TEST_TRANSFER_PHASE"] = str(phase)
        installer = self.package / "Install-RemoteOpsMcp.ps1"
        script = installer.read_text(encoding="utf-8-sig")
        boundary = "        if (-not $process.WaitForExit($helperTimeoutMilliseconds)) {"
        self.assertEqual(script.count(boundary), 1)
        script = script.replace(boundary,
                                '        if ($Arguments -contains "--setup-stdin") { [IO.File]::WriteAllText($env:INSTALLER_TEST_TRANSFER_PHASE, "input transferred") }\n' + boundary)
        installer.write_text(script, encoding="utf-8-sig")
        # Exceed buffering so a reader which never consumes input blocks Write.
        self.setup_file.write_text("isolated dummy input " * 65536, encoding="utf-8")
        started = time.monotonic()
        try:
            result = self.run_installer()
            self.assertNotEqual(result.returncode, 0)
            self.assertLess(time.monotonic() - started, 25)
            self.assertTrue(marker.exists(), "Fault helper did not start")
            self.assertFalse(fixture_process_alive(int(marker.read_text())),
                             "Installer left its failed setup helper running")
            self.assertEqual(self.config.read_bytes(), self.original.encode())
            if close_reader and os.name == "nt":
                details = json.loads(diagnostic.read_text())
                self.assertTrue(details["closed"])
                self.assertTrue(details["pipe"])
                self.assertTrue(details["crt_same"], "CRT has a different stdin handle; fixture needs explicit closure")
                print("closed-reader diagnostic: " + json.dumps(details) +
                      "; reached_process_wait=" + str(phase.exists()), flush=True)
            if not close_reader:
                self.assertFalse(phase.exists(), "Nonreading fixture unexpectedly accepted all input")
        finally:
            # Test failures must not themselves leak the deliberately hung fixture.
            if marker.exists():
                pid = int(marker.read_text())
                if fixture_process_alive(pid):
                    os.kill(pid, signal.SIGTERM)

    def test_windows_broken_stdin_terminates_helper(self):
        self.assert_stalled_helper_cleanup(close_reader=True)

    def test_windows_nonreading_stdin_terminates_helper(self):
        self.assert_stalled_helper_cleanup(close_reader=False)

    def test_hidden_setup_prompt(self):
        self.assert_success(self.run_installer(code=True, input_content=SETUP + "\n"))

    def run_verifier(self, *, output_encoding=None, extra=()):
        if self.target == "windows":
            command = [self.powershell, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File",
                       str(self.package / "Test-RemoteOpsMcp.ps1"), "-SkipNetwork"]
            if output_encoding is not None:
                self.env["INSTALLER_TEST_VERIFIER"] = str(self.package / "Test-RemoteOpsMcp.ps1")
                self.env["INSTALLER_TEST_VERIFIER_ARGUMENTS"] = json.dumps(list(extra))
                wrapper = ("$ErrorActionPreference = 'Stop'; "
                           "[Console]::OutputEncoding = [Text.Encoding]::GetEncoding(" + str(output_encoding) + "); "
                           "$values = ConvertFrom-Json $env:INSTALLER_TEST_VERIFIER_ARGUMENTS; "
                           "$extraArguments = @{}; for ($i = 0; $i -lt $values.Count; $i += 2) { "
                           "$extraArguments[$values[$i].TrimStart('-')] = $values[$i + 1] }; "
                           "& $env:INSTALLER_TEST_VERIFIER -SkipNetwork @extraArguments")
                command = [self.powershell, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", wrapper]
            else:
                command += list(extra)
        else:
            command = ["bash", str(self.package / "test-remoteops-mcp.sh"), "--skip-network"]
        result = subprocess.run(command, capture_output=True, text=True, encoding="utf-8", errors="replace", env=self.env, timeout=30)
        self.assertNotIn(DUMMY_GRANT, result.stdout + result.stderr)
        return result

    def assert_verifier_success(self):
        result = self.run_verifier()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("--check-credential", self.calls.read_text())
        self.assertIn("--inspect-codex", self.calls.read_text())

    def test_installed_verifier_uses_native_credential_helper(self):
        self.assert_success(self.run_installer())
        self.assert_verifier_success()

    def configure_verifier_command(self, executable):
        subprocess.run([str(self.real_helper), "--configure-codex", str(self.config),
                        "--mcp-command", str(executable),
                        "--mcp-config", str(self.codex / "remoteops/controller-config.json"),
                        "--mcp-mode", "agent-controlled"],
                       capture_output=True, check=True, env=self.env)

    def prepare_windows_candidate(self):
        if self.target != "windows":
            self.skipTest("Windows side-by-side installation verifier")
        self.assert_success(self.run_installer())
        directory = self.codex / "remoteops/candidates/候選 spaces & protocol18"
        directory.mkdir(parents=True)
        for name in ["remoteops-controller-mcp.exe", "remoteops-credential-prompt.exe"]:
            shutil.copy2(self.binary, directory / name)
        self.configure_verifier_command(directory / "remoteops-controller-mcp.exe")
        return directory

    def candidate_arguments(self, directory):
        return ["-CandidateDirectory", str(directory),
                "-ExpectedMcpSha256", hashlib.sha256((directory / "remoteops-controller-mcp.exe").read_bytes()).hexdigest(),
                "-ExpectedCredentialPromptSha256", hashlib.sha256((directory / "remoteops-credential-prompt.exe").read_bytes()).hexdigest()]

    def forbid_fixture_execution(self, executable=None):
        marker = self.root / "unexpected-candidate-execution"
        if executable is None:
            self.env["INSTALLER_TEST_EXECUTION_MARKER"] = str(marker)
        else:
            self.env["INSTALLER_TEST_FORBIDDEN_EXECUTABLE"] = str(executable)
            self.env["INSTALLER_TEST_FORBIDDEN_MARKER"] = str(marker)
        return marker

    def assert_candidate_rejected_without_execution(self, arguments, marker):
        previous = self.config.read_bytes()
        result = self.run_verifier(extra=arguments)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(marker.exists(), "Verifier executed an untrusted fixture program")
        self.assertEqual(self.config.read_bytes(), previous)

    def write_candidate_manifest(self, directory):
        entries = []
        for name in ["remoteops-controller-mcp.exe", "remoteops-credential-prompt.exe"]:
            content = (directory / name).read_bytes()
            entries.append({"file": name, "bytes": len(content), "sha256": hashlib.sha256(content).hexdigest()})
        manifest = {"schema_version": 1, "component": "remoteops-mcp", "version": VERSION,
                    "credential_prompt_version": PROMPT_VERSION, "protocol": 20,
                    "contains_credentials": False, "files": entries}
        path = directory / "manifest.json"
        path.write_text(json.dumps(manifest), encoding="utf-8")
        return path, manifest

    def test_windows_candidate_verifier_accepts_matching_component_manifest(self):
        directory = self.prepare_windows_candidate()
        self.write_candidate_manifest(directory)
        result = self.run_verifier(extra=self.candidate_arguments(directory))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_windows_candidate_verifier_rejects_invalid_manifest_before_execution(self):
        directory = self.prepare_windows_candidate()
        arguments = self.candidate_arguments(directory)
        path, manifest = self.write_candidate_manifest(directory)
        marker = self.forbid_fixture_execution(directory / "remoteops-controller-mcp.exe")
        variants = [dict(manifest, version="0.0.0"), dict(manifest, files=manifest["files"][:1]),
                    dict(manifest, contains_credentials=True)]
        altered = json.loads(json.dumps(manifest))
        altered["files"][0]["sha256"] = "0" * 64
        variants.append(altered)
        traversal = json.loads(json.dumps(manifest))
        traversal["files"][0]["file"] = "../remoteops-controller-mcp.exe"
        variants.append(traversal)
        duplicate = json.loads(json.dumps(manifest))
        duplicate["files"].append(dict(duplicate["files"][0]))
        variants.append(duplicate)
        for variant in variants:
            with self.subTest(manifest=variant):
                path.write_text(json.dumps(variant), encoding="utf-8")
                self.assert_candidate_rejected_without_execution(arguments, marker)

    def test_windows_candidate_verifier_accepts_unicode_and_uses_selected_helper(self):
        directory = self.prepare_windows_candidate()
        marker = self.forbid_fixture_execution(self.codex / "remoteops/remoteops-credential-prompt.exe")
        for encoding in [None, 437, 1252]:
            with self.subTest(console_encoding=encoding):
                result = self.run_verifier(extra=self.candidate_arguments(directory), output_encoding=encoding)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(marker.exists(), "Candidate verification used the old installation's helper")

    def test_windows_candidate_verifier_requires_all_three_trust_parameters(self):
        directory = self.prepare_windows_candidate()
        arguments = self.candidate_arguments(directory)
        marker = self.forbid_fixture_execution(directory / "remoteops-controller-mcp.exe")
        for partial in [[], arguments[:2], arguments[:4], arguments[2:]]:
            with self.subTest(arguments=partial):
                self.assert_candidate_rejected_without_execution(partial, marker)

    def test_windows_candidate_verifier_rejects_outside_and_nested_directories(self):
        directory = self.prepare_windows_candidate()
        arguments = self.candidate_arguments(directory)
        marker = self.forbid_fixture_execution()
        for selected in [self.root / "outside", directory / "nested"]:
            with self.subTest(directory=selected):
                shutil.copytree(directory, selected, ignore=shutil.ignore_patterns("nested"))
                self.configure_verifier_command(selected / "remoteops-controller-mcp.exe")
                self.assert_candidate_rejected_without_execution(
                    ["-CandidateDirectory", str(selected)] + arguments[2:], marker)

    def test_windows_candidate_verifier_checks_both_hashes_before_execution(self):
        directory = self.prepare_windows_candidate()
        arguments = self.candidate_arguments(directory)
        marker = self.forbid_fixture_execution()
        for position, value in [(3, "0" * 64), (5, "0" * 64), (3, "invalid-sha256")]:
            with self.subTest(parameter=arguments[position - 1], value=value):
                invalid = arguments.copy()
                invalid[position] = value
                self.assert_candidate_rejected_without_execution(invalid, marker)

    def test_schema_failure_rejected_before_installation_or_enrollment(self):
        self.env["INSTALLER_TEST_SCHEMA_FAILURE"] = "1"
        before = self.config.read_bytes() if self.config.exists() else None
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.config.read_bytes() if self.config.exists() else None, before)
        self.assertNotIn("--setup-enroll", self.calls.read_text())
        self.assertFalse((self.codex / "remoteops/controller-config.json").exists())

    def test_windows_candidate_verifier_runs_offline_schema_check_and_rejects_failure(self):
        directory = self.prepare_windows_candidate()
        result = self.run_verifier(extra=self.candidate_arguments(directory))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("--check-tool-schemas", self.calls.read_text())
        self.env["INSTALLER_TEST_SCHEMA_FAILURE"] = "1"
        result = self.run_verifier(extra=self.candidate_arguments(directory))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_windows_candidate_verifier_requires_exact_mcp_and_helper_versions(self):
        directory = self.prepare_windows_candidate()
        for variable, version in [("INSTALLER_TEST_MCP_VERSION", VERSION + "0"),
                                  ("INSTALLER_TEST_PROMPT_VERSION", "0.2.0-preview.50")]:
            with self.subTest(program=variable):
                self.env[variable] = version
                try:
                    result = self.run_verifier(extra=self.candidate_arguments(directory))
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                finally:
                    self.env.pop(variable)

    def test_windows_candidate_verifier_rejects_missing_helper_before_execution(self):
        directory = self.prepare_windows_candidate()
        arguments = self.candidate_arguments(directory)
        (directory / "remoteops-credential-prompt.exe").unlink()
        marker = self.forbid_fixture_execution()
        self.assert_candidate_rejected_without_execution(arguments, marker)

    def test_windows_candidate_verifier_rejects_different_configured_command(self):
        directory = self.prepare_windows_candidate()
        outside = self.root / "remoteops-controller-mcp.exe"
        shutil.copy2(self.binary, outside)
        self.configure_verifier_command(outside)
        marker = self.forbid_fixture_execution(outside)
        self.assert_candidate_rejected_without_execution(self.candidate_arguments(directory), marker)

    def test_windows_candidate_verifier_rejects_reparse_directory_before_execution(self):
        directory = self.prepare_windows_candidate()
        arguments = self.candidate_arguments(directory)
        alias = directory.parent / "directory alias"
        if os.name == "nt":
            subprocess.run(["cmd.exe", "/c", "mklink", "/J", str(alias), str(directory)],
                           capture_output=True, check=True)
        else:
            alias.symlink_to(directory, target_is_directory=True)
        marker = self.forbid_fixture_execution()
        self.assert_candidate_rejected_without_execution(
            ["-CandidateDirectory", str(alias)] + arguments[2:], marker)

    def test_windows_candidate_verifier_rejects_reparse_executables_before_execution(self):
        directory = self.prepare_windows_candidate()
        arguments = self.candidate_arguments(directory)
        marker = self.forbid_fixture_execution()
        for name in ["remoteops-controller-mcp.exe", "remoteops-credential-prompt.exe"]:
            with self.subTest(executable=name):
                executable = directory / name
                executable.unlink()
                try:
                    executable.symlink_to(self.binary)
                except OSError as error:
                    if os.name == "nt" and getattr(error, "winerror", None) == 1314:
                        self.skipTest("File symlinks require Windows Developer Mode or symlink privilege")
                    raise
                try:
                    self.assert_candidate_rejected_without_execution(arguments, marker)
                finally:
                    executable.unlink()
                    shutil.copy2(self.binary, executable)

    def test_windows_installation_alias_preserves_active_executable(self):
        if self.target != "windows":
            self.skipTest("Windows equivalent-path cleanup regression")
        alias_component = self.home / "alias component"
        alias_component.mkdir()
        aliases = [("dot segments", str(alias_component / ".." / self.codex.name))]
        if os.name == "nt":
            import ctypes
            from ctypes import wintypes
            kernel = ctypes.WinDLL("kernel32", use_last_error=True)
            kernel.GetShortPathNameW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
            kernel.GetShortPathNameW.restype = wintypes.DWORD
            buffer = ctypes.create_unicode_buffer(32768)
            length = kernel.GetShortPathNameW(str(self.codex.resolve()), buffer, len(buffer))
            if not length:
                raise ctypes.WinError(ctypes.get_last_error())
            self.assertLess(length, len(buffer), "Short-path fixture was truncated")
            # Volumes may disable 8.3 aliases; dot segments still test the same
            # lexical-vs-filesystem bug without changing any volume settings.
            if buffer.value.lower() != str(self.codex.resolve()).lower():
                aliases.append(("8.3 path", buffer.value))
        for kind, alias in aliases:
            with self.subTest(alias=kind):
                self.env["CODEX_HOME"] = alias
                install_directory = self.codex / "remoteops"
                install_directory.mkdir(exist_ok=True)
                obsolete = install_directory / "remoteops-controller-mcp-0.0.0.exe"
                obsolete.write_bytes(b"obsolete isolated dummy executable")
                self.assert_success(self.run_installer())
                inspection = subprocess.run(
                    [str(self.real_helper), "--inspect-codex", str(self.config)],
                    capture_output=True, text=True, encoding="utf-8", check=True, env=self.env)
                active = Path(json.loads(inspection.stdout)["command"])
                self.assertTrue(active.is_file(), "Cleanup deleted the configured active executable")
                self.assertFalse(obsolete.exists(), "Cleanup did not remove the obsolete executable")
                self.assert_verifier_success()

    def test_windows_verifier_reads_utf8_independently_of_console_encoding(self):
        if self.target != "windows":
            self.skipTest("Windows native UTF-8 inspection decoding regression")
        self.assert_success(self.run_installer())
        for code_page in [437, 1252]:
            with self.subTest(code_page=code_page):
                result = self.run_verifier(output_encoding=code_page)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_verifier_accepts_json_nulls_without_modification(self):
        self.assert_success(self.run_installer())
        connection_path = self.codex / "remoteops/controller-config.json"
        connection = json.loads(connection_path.read_text())
        connection.update(ca_cert=None, tls_fingerprint=None)
        connection_path.write_text(json.dumps(connection, indent=2))
        original = connection_path.read_bytes()
        self.assert_verifier_success()
        self.assertEqual(connection_path.read_bytes(), original)

    def test_verifier_rejects_malformed_connection_json_without_modification(self):
        self.assert_success(self.run_installer())
        connection_path = self.codex / "remoteops/controller-config.json"
        valid = connection_path.read_bytes()
        # An otherwise valid owner_id is not enough: the complete JSON must parse.
        for malformed in [valid + b" trailing-data", valid[:-1], b"{not-json}"]:
            with self.subTest(malformed=malformed):
                connection_path.write_bytes(malformed)
                result = self.run_verifier()
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(connection_path.read_bytes(), malformed)

    def test_verifier_rejects_command_outside_installation(self):
        self.assert_success(self.run_installer())
        outside = self.root / ("remoteops-controller-mcp-" + VERSION + (".exe" if self.target == "windows" else ""))
        shutil.copy2(self.binary, outside)
        marker = self.root / "unexpected-execution"
        self.env["INSTALLER_TEST_FORBIDDEN_EXECUTABLE"] = str(outside)
        self.env["INSTALLER_TEST_FORBIDDEN_MARKER"] = str(marker)
        # Use the real editor, not a textual replacement that assumes TOML's
        # basic-string escaping (Windows paths may be emitted as literal strings).
        subprocess.run([str(self.real_helper), "--configure-codex", str(self.config),
                        "--mcp-command", str(outside),
                        "--mcp-config", str(self.codex / "remoteops/controller-config.json"),
                        "--mcp-mode", "agent-controlled"],
                       capture_output=True, check=True, env=self.env)
        inspection = subprocess.run([str(self.real_helper), "--inspect-codex", str(self.config)],
                                    capture_output=True, text=True, encoding="utf-8", check=True, env=self.env)
        self.assertEqual(json.loads(inspection.stdout)["command"], str(outside),
                         "Outside-installation fixture did not change the actual command")
        result = self.run_verifier()
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(marker.exists(), "Verifier executed an out-of-installation command")

    def test_macos_uninstall_removes_credential_before_config(self):
        if self.target != "macos":
            self.skipTest("Windows has no bundled uninstaller")
        self.seed_independent_skill()
        self.assert_success(self.run_installer())
        result = subprocess.run(["bash", str(self.package / "uninstall-remoteops-mcp.sh")],
                                capture_output=True, text=True, env=self.env, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("--remove-credential", self.calls.read_text())
        self.assertNotIn("[mcp_servers.remoteops]", self.config.read_text())
        self.assertFalse((self.codex / "remoteops/controller-config.json").exists())
        self.assertFalse((self.codex / "remoteops/setup-state.json").exists())
        for path, content in self.skill_sentinels.items():
            self.assertEqual(path.read_bytes(), content)

    def test_changed_file_does_not_change_confirmed_input(self):
        self.env["INSTALLER_TEST_MUTATE_FILE"] = str(self.setup_file)
        self.assert_success(self.run_installer())
        self.assertEqual(self.setup_file.read_text(), "invalid")

    def test_stdin_requires_destination_confirmation(self):
        result = self.run_installer(stdin=True, confirm=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("--setup-enroll", self.calls.read_text())
        self.assertEqual(self.config.read_bytes(), self.original.encode())

    def test_interactive_decline_does_not_enroll(self):
        result = self.run_installer(confirm=False, input_content="no\n")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("--setup-enroll", self.calls.read_text())
        self.assertEqual(self.config.read_bytes(), self.original.encode())

    def test_invalid_input_fails_before_config_change(self):
        self.setup_file.write_text("invalid")
        self.expected.write_text("invalid")
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("--setup-enroll", self.calls.read_text())
        self.assertEqual(self.config.read_bytes(), self.original.encode())

    def test_failed_enrollment_retains_checkpoint_and_retry_succeeds(self):
        self.env["INSTALLER_TEST_FAILURE"] = "enroll"
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.config.read_bytes(), self.original.encode())
        state = self.codex / "remoteops/setup-state.json"
        checkpoint = state.read_bytes()
        self.env.pop("INSTALLER_TEST_FAILURE")
        self.assert_success(self.run_installer())
        self.assertEqual(state.read_bytes(), checkpoint)

    def test_failed_self_check_does_not_register_or_report_success(self):
        self.env["INSTALLER_TEST_FAILURE"] = "self-check"
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("已安装", result.stdout)
        self.assertEqual(self.config.read_bytes(), self.original.encode())
        self.assertTrue((self.codex / "remoteops/setup-state.json").exists())
        self.assertFalse((self.codex / "remoteops/controller-config.json").exists())

    def test_failed_replacement_preserves_working_connection(self):
        self.assert_success(self.run_installer())
        live_config = self.codex / "remoteops/controller-config.json"
        previous_connection = live_config.read_bytes()
        previous_codex = self.config.read_bytes()
        self.env["INSTALLER_TEST_FAILURE"] = "self-check"
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(live_config.read_bytes(), previous_connection)
        self.assertEqual(self.config.read_bytes(), previous_codex)

    def test_invalid_codex_config_fails_before_install_or_enrollment(self):
        invalid = '[mcp_servers\ncommand = "broken"\n'
        self.config.write_text(invalid)
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.config.read_text(), invalid)
        self.assertFalse((self.codex / "remoteops").exists())
        self.assertNotIn("--setup-enroll", self.calls.read_text())

    def test_fully_quoted_remoteops_header_uses_real_toml_editor(self):
        self.config.write_text(self.original + '["mcp_servers"."remoteops"]\ncommand = "old"\n')
        self.assert_success(self.run_installer())
        self.assertNotIn('command = "old"', self.config.read_text())
        self.assert_verifier_success()

    def test_unrelated_multiline_literal_preserved(self):
        self.original += "notes = " + "'" * 3 + "\n[mcp_servers.remoteops]\nnot a real table\n" + "'" * 3 + "\n"
        self.config.write_text(self.original)
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(self.config.read_text().startswith(self.original))
        self.assertEqual(self.config.read_text().count("[mcp_servers.remoteops]"), 2)
        self.assert_verifier_success()

    def test_replaces_only_remoteops_including_quoted_nested_tables(self):
        old = ('  [mcp_servers."remoteops"] # previous install\ncommand = "old"\n'
               '[mcp_servers.\'remoteops\'.tools.old]\napproval_mode = "prompt"\n')
        tail = '[[unrelated.array]]\nvalue = "preserve"\n'
        self.config.write_text(self.original + old + tail)
        self.assert_success(self.run_installer())
        value = self.config.read_text()
        self.assertIn(tail, value)
        self.assertNotIn('command = "old"', value)
        self.assertNotIn("tools.old", value)

    def test_preserves_mixed_newlines_and_no_final_newline(self):
        # Preserve each unrelated byte; a separator before the new section is OK.
        original = b'# exact comments\r\nmodel = "example"\n[mcp_servers.other]\r\ncommand = "other"'
        self.config.write_bytes(original)
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(self.config.read_bytes().startswith(original))

    def assert_rejected_before_installation(self, extra=()):
        before = {path.relative_to(self.codex): path.read_bytes()
                  for path in self.codex.rglob("*") if path.is_file()}
        result = self.run_installer(setup=False, extra=extra)
        self.assertNotEqual(result.returncode, 0)
        expected_message = "UpgradeExisting" if self.target == "windows" and not extra else "Token"
        self.assertIn(expected_message, result.stdout + result.stderr)
        self.assertNotIn("legacy-dummy-token-must-remain-untouched", result.stdout + result.stderr)
        self.assertFalse(self.calls.exists(), "Rejected installation executed the setup helper")
        self.assertFalse((self.root / "security-calls").exists(), "Rejected installation accessed Keychain")
        after = {path.relative_to(self.codex): path.read_bytes()
                 for path in self.codex.rglob("*") if path.is_file()}
        self.assertEqual(after, before)
        self.assertFalse((self.home / ".agents").exists())
        self.assertFalse((self.codex / "skills").exists())
        self.assertFalse((self.codex / "remoteops").exists())

    def test_missing_setup_rejected_with_existing_legacy_environment(self):
        self.assert_rejected_before_installation()

    def test_legacy_manual_installation_rejected_before_changes(self):
        if self.target == "windows":
            arguments = ["-RelayAddress", "relay.example.com:7443", "-OwnerId",
                         "33333333-3333-4333-8333-333333333333", "-SkipTokenPrompt"]
        else:
            arguments = ["--relay", "relay.example.com:7443", "--owner-id",
                         "33333333-3333-4333-8333-333333333333", "--skip-token-prompt"]
        self.assert_rejected_before_installation(arguments)

    def test_each_legacy_parameter_rejected_before_changes(self):
        if self.target == "windows":
            arguments = [["-RelayAddress", "relay.example.com:7443"], ["-OwnerId", "33333333-3333-4333-8333-333333333333"],
                         ["-ServerName", "relay.example.com"], ["-CaCert", "missing-ca.pem"],
                         ["-TlsFingerprint", "0" * 64], ["-SkipTokenPrompt"]]
        else:
            arguments = [["--relay", ""], ["--owner-id", ""], ["--server-name", ""],
                         ["--ca-cert", ""], ["--tls-fingerprint", ""], ["--skip-token-prompt"]]
        for argument in arguments:
            with self.subTest(argument=argument[0]):
                self.assert_rejected_before_installation(argument)

    def test_manual_and_setup_parameters_cannot_mix(self):
        extra = ["-RelayAddress", "relay.example.com:7443"] if self.target == "windows" else ["--relay", "relay.example.com:7443"]
        result = self.run_installer(extra=extra)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.calls.exists())
        self.assertEqual(self.config.read_bytes(), self.original.encode())

    def test_multiple_sources_cannot_mix(self):
        extra = ["-SetupCode"] if self.target == "windows" else ["--setup-code"]
        result = self.run_installer(extra=extra)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.calls.exists())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=["macos", "windows", "all"], default="all")
    parser.add_argument("--powershell", default="powershell.exe" if os.name == "nt" else "pwsh")
    parser.add_argument("--helper", type=Path, help="Use an already-built real MCP binary for TOML editing; otherwise build it")
    parser.add_argument("--check-versions", action="store_true",
                        help="Check package templates against Cargo.toml without building or running installers (Python 3.11+)")
    options = parser.parse_args()
    InstallerVersionTests.targets = ("windows", "macos") if options.platform == "all" else (options.platform,)
    version_suite = unittest.defaultTestLoader.loadTestsFromTestCase(InstallerVersionTests)
    if not unittest.TextTestRunner(verbosity=2).run(version_suite).wasSuccessful():
        return 1
    if options.check_versions:
        return 0
    if options.helper is None:
        subprocess.run(["cargo", "build", "--locked", "-p", "remoteops-controller-mcp"], cwd=ROOT, check=True)
        options.helper = ROOT / "target/debug" / ("remoteops-controller-mcp.exe" if os.name == "nt" else "remoteops-controller-mcp")
    options.helper = options.helper.resolve(strict=True)
    version = subprocess.run([str(options.helper), "--version"], capture_output=True, text=True, check=True).stdout
    if VERSION not in version:
        parser.error("Real helper version does not match installer fixtures; build the current MCP first.")
    suite = unittest.TestSuite()
    targets = ["macos", "windows"] if options.platform == "all" else [options.platform]
    for target in targets:
        if target == "macos" and os.name == "nt":
            parser.error("Run macOS installer tests on macOS or Linux, not Windows.")
        test_type = type(target.title() + "InstallerTests", (InstallerTests,), {"target": target, "powershell": options.powershell, "real_helper": options.helper})
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(test_type))
    return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
