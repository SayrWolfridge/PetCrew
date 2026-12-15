from __future__ import annotations

import json
import os
from pathlib import Path, PureWindowsPath
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import desktop_cli

LOCAL = r"C:\Profiles\Owner\AppData\Local"
SYSTEM = r"C:\Windows"
ROOT = LOCAL + r"\OpenAI\Codex\bin"
ANCHOR = ROOT + r"\0123456789abcdef\codex.exe"
CANDIDATE = ROOT + r"\fedcba9876543210\codex.exe"


class DesktopCliTests(unittest.TestCase):
    def setup_runners(self, *, record=None, probe_results=None):
        record = record or {"executable": CANDIDATE, "desktop_pid": 12,
                            "cli_pid": 13, "status": "verified"}
        helper_calls, process_calls = [], []
        def helper(argv, **kw):
            helper_calls.append((argv, kw))
            return SimpleNamespace(returncode=0, stdout=json.dumps(record).encode())
        results = probe_results or [
            SimpleNamespace(returncode=0, stdout=b"codex-cli 0.1.2\n", stderr=b""),
            SimpleNamespace(returncode=0, stdout=b"--thread <ID> --message <TEXT>", stderr=b""),
        ]
        def process(argv, **kw):
            process_calls.append((argv, kw))
            return results.pop(0)
        kwargs = dict(environ={"LOCALAPPDATA": LOCAL, "SystemRoot": SYSTEM},
                      helper_runner=helper, process_runner=process,
                      ordinary_path=lambda *_a, **_k: True, platform="nt")
        return helper_calls, process_calls, kwargs

    def test_resolves_verified_managed_candidate_and_checks_bounded_hidden_calls(self):
        helper_calls, process_calls, kwargs = self.setup_runners()
        result = desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs)
        self.assertEqual(result, Path(CANDIDATE))
        argv, options = helper_calls[0]
        self.assertEqual(argv[:4], [SYSTEM + r"\System32\WindowsPowerShell\v1.0\powershell.exe",
                                    "-NoLogo", "-NoProfile", "-NonInteractive"])
        self.assertEqual(argv[4], "-File")
        self.assertEqual(argv[6:], ["-NativeRoot", ROOT])
        self.assertEqual(options["timeout"], 20)
        self.assertIs(options["stdin"], subprocess.DEVNULL)
        self.assertIs(options["shell"], False)
        self.assertEqual([call[0][1:] for call in process_calls], [["--version"], ["queue", "--help"]])
        for _argv, opts in process_calls:
            self.assertEqual(opts["timeout"], 3)
            self.assertIs(opts["stdin"], subprocess.DEVNULL)
            self.assertIs(opts["shell"], False)

    def test_managed_lookup_fails_closed_off_windows_or_bad_anchor_root(self):
        for anchor, env, platform in (
            (Path(r"C:\elsewhere\codex.exe"), {"LOCALAPPDATA": LOCAL, "SystemRoot": SYSTEM}, "nt"),
            (Path(ROOT + r"\ABCDEF0123456789\codex.exe"), {"LOCALAPPDATA": LOCAL, "SystemRoot": SYSTEM}, "nt"),
            (Path(ANCHOR), {"LOCALAPPDATA": r"relative\local", "SystemRoot": SYSTEM}, "nt"),
            (Path(ANCHOR), {"LOCALAPPDATA": LOCAL, "SystemRoot": SYSTEM}, "posix"),
        ):
            with self.subTest(anchor=anchor, platform=platform):
                self.assertIsNone(desktop_cli.resolve_desktop_cli(
                    anchor, environ=env, platform=platform,
                    helper_runner=lambda *_a, **_k: self.fail("helper must not run"),
                    ordinary_path=lambda *_a, **_k: True))

    def test_slow_complete_identity_validation_gets_one_bounded_budget(self):
        helpers, probes, kwargs = self.setup_runners()
        original = kwargs['helper_runner']
        def slow_identity(argv, **options):
            if options['timeout'] < 15:
                raise subprocess.TimeoutExpired(argv, options['timeout'])
            return original(argv, **options)
        kwargs['helper_runner'] = slow_identity
        self.assertEqual(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs), Path(CANDIDATE))
        self.assertEqual(len(helpers), 1)
        self.assertEqual(helpers[0][1]['timeout'], 20)
        self.assertEqual(len(probes), 2)

    def test_rejects_bad_json_schema_or_pid_without_probing_candidate(self):
        records = [b"{}", {"executable": CANDIDATE, "desktop_pid": True, "cli_pid": 13, "status": "verified"},
                   {"executable": CANDIDATE, "desktop_pid": 12, "cli_pid": 13, "status": "other", "extra": 1}]
        for value in records:
            helper_calls, process_calls, kwargs = self.setup_runners()
            payload = value if isinstance(value, bytes) else json.dumps(value).encode()
            kwargs["helper_runner"] = lambda *_a, **_k: SimpleNamespace(returncode=0, stdout=payload)
            self.assertIsNone(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs))
            self.assertEqual(process_calls, [])
        helper_calls, process_calls, kwargs = self.setup_runners()
        kwargs["helper_runner"] = lambda *_a, **_k: SimpleNamespace(returncode=0, stdout=b"x" * 4097)
        self.assertIsNone(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs))
        self.assertEqual(process_calls, [])

    def test_rejects_foreign_candidate_and_reparse_path(self):
        record = {"executable": r"C:\other\codex.exe", "desktop_pid": 12, "cli_pid": 13, "status": "verified"}
        _, process_calls, kwargs = self.setup_runners(record=record)
        self.assertIsNone(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs))
        self.assertEqual(process_calls, [])
        _, process_calls, kwargs = self.setup_runners()
        kwargs["ordinary_path"] = lambda path, **_kw: PureWindowsPath(str(path)) != PureWindowsPath(CANDIDATE)
        self.assertIsNone(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs))
        self.assertEqual(process_calls, [])

    def test_probe_timeout_nonzero_oversize_unsupported_and_missing_message(self):
        scenarios = [
            [SimpleNamespace(returncode=0, stdout=b"codex-cli 1", stderr=b"")],
            [SimpleNamespace(returncode=7, stdout=b"codex-cli 1", stderr=b"")],
            [SimpleNamespace(returncode=0, stdout=b"x" * 8193, stderr=b"")],
            [SimpleNamespace(returncode=0, stdout=b"Codex 1", stderr=b"")],
            [SimpleNamespace(returncode=0, stdout=b"codex-cli 1", stderr=b""),
             SimpleNamespace(returncode=0, stdout=b"--thread only", stderr=b"")],
        ]
        for results in scenarios:
            _, _calls, kwargs = self.setup_runners(probe_results=results)
            self.assertIsNone(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs))
        _, _calls, kwargs = self.setup_runners()
        kwargs["process_runner"] = lambda *_a, **_k: (_ for _ in ()).throw(subprocess.TimeoutExpired("probe", 3))
        self.assertIsNone(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs))

    def test_helper_failure_and_untrusted_environment_are_closed(self):
        _, calls, kwargs = self.setup_runners()
        kwargs["helper_runner"] = lambda *_a, **_k: SimpleNamespace(returncode=5, stdout=b"")
        self.assertIsNone(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs))

    @unittest.skipUnless(os.name == "nt", "Windows path-component behavior requires Windows")
    def test_historical_anchor_allows_only_missing_final_hash_or_executable(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary) / "OpenAI" / "Codex" / "bin"
            base.mkdir(parents=True)
            missing_anchor = PureWindowsPath(str(base / "0123456789abcdef" / "codex.exe"))
            self.assertTrue(desktop_cli._ordinary_windows_path(missing_anchor, allow_missing_leaf=True))
            early_missing = PureWindowsPath(str(Path(temporary) / "missing" / "OpenAI" / "Codex" / "bin" /
                                                "0123456789abcdef" / "codex.exe"))
            self.assertFalse(desktop_cli._ordinary_windows_path(early_missing, allow_missing_leaf=True))
            real_lstat = Path.lstat
            def permission_failure(path):
                if path.name == "0123456789abcdef":
                    raise PermissionError("injected permission denial")
                return real_lstat(path)
            with mock.patch.object(Path, "lstat", permission_failure):
                self.assertFalse(desktop_cli._ordinary_windows_path(missing_anchor, allow_missing_leaf=True))

    def test_default_bounded_runner_handles_devnull_stderr_and_caps_output(self):
        code = "import sys; sys.stdout.write('x' * 20000)"
        result = desktop_cli._run(
            [sys.executable, "-c", code], timeout=5, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, shell=False, creationflags=0,
        )
        self.assertEqual(result.returncode, 0)
        self.assertEqual(len(result.stdout), 8193)
        self.assertEqual(result.stderr, b"")

    @unittest.skipUnless(os.name == "nt", "behavioral PowerShell fixture requires Windows PowerShell")
    def test_powershell_identity_helper_with_mocked_system_queries(self):
        system_root = os.environ.get("SystemRoot")
        ps = Path(system_root) / "System32" / "WindowsPowerShell" / "v1.0" / "powershell.exe"
        if not ps.is_file():
            self.skipTest("absolute Windows PowerShell executable is unavailable")
        helper = Path(__file__).parents[1] / "scripts" / "resolve_desktop_cli.ps1"
        local = os.environ["LOCALAPPDATA"]
        native_root = str(Path(local) / "OpenAI" / "Codex" / "bin")
        desktop_root = str(Path(os.environ["ProgramFiles"]) / "WindowsApps" /
                           "OpenAI.Codex_1.2.3_x64__2p2nqsd0c76g0" / "app")
        desktop_exe = str(Path(desktop_root) / "ChatGPT.exe")
        cli_exe = str(Path(native_root) / "0123456789abcdef" / "codex.exe")
        second_cli = str(Path(native_root) / "fedcba9876543210" / "codex.exe")
        cases = ("positive", "renderers", "other_owner", "bad_signer", "helper_parent",
                 "wrong_programfiles", "ambiguous", "reparse", "pid_reuse")
        for case in cases:
            with self.subTest(case=case):
                fixture = r'''
$ErrorActionPreference = 'Stop'
$global:Scenario = '__CASE__'
$global:CurrentSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$global:CliPath = '__CLI__'
$global:SecondCliPath = '__CLI2__'
$global:DesktopPath = '__DESKTOP__'
$global:SignatureStatus = if ($global:Scenario -eq 'bad_signer') { 'HashMismatch' } else { 'Valid' }
$global:Subject = 'CN="OpenAI OpCo, LLC", O="OpenAI OpCo, LLC", L=San Francisco, S=California, C=US'
$global:SignatureCalls = 0
$global:OwnerCalls = 0
$global:IdentityReads = @{}
$global:DesktopPid = 100
$global:CliPid = 101
$global:Desktop = [pscustomobject]@{ ProcessId=100; ParentProcessId=4; Name='ChatGPT.exe'; ExecutablePath=$global:DesktopPath; CommandLine='ChatGPT.exe'; CreationDate='desktop-created'; OwnerSid=$global:CurrentSid }
$owner = if ($global:Scenario -eq 'other_owner') { 'S-1-5-21-999-888-777-1000' } else { $global:CurrentSid }
$parent = if ($global:Scenario -eq 'helper_parent') { 333 } else { 100 }
$global:Cli = [pscustomobject]@{ ProcessId=101; ParentProcessId=$parent; Name='codex.exe'; ExecutablePath=$global:CliPath; CommandLine='codex.exe app-server'; CreationDate='cli-created'; OwnerSid=$owner }
$global:Rows = @($global:Desktop, $global:Cli)
if ($global:Scenario -eq 'wrong_programfiles') { $global:Desktop.ExecutablePath = 'C:\Wrong\WindowsApps\OpenAI.Codex_1.2.3_x64__2p2nqsd0c76g0\app\ChatGPT.exe' }
if ($global:Scenario -eq 'ambiguous') { $global:Rows += [pscustomobject]@{ ProcessId=102; ParentProcessId=100; Name='codex.exe'; ExecutablePath=$global:SecondCliPath; CommandLine='codex.exe app-server'; CreationDate='cli2-created'; OwnerSid=$global:CurrentSid } }
if ($global:Scenario -eq 'renderers') {
    $global:Rows = @()
    for ($i = 0; $i -lt 20; $i++) {
        $global:Rows += [pscustomobject]@{ ProcessId=(200 + $i); ParentProcessId=4; Name='ChatGPT.exe'; ExecutablePath=$global:DesktopPath; CommandLine='ChatGPT.exe'; CreationDate=('desktop-' + $i); OwnerSid=$global:CurrentSid }
    }
    $global:Cli.ParentProcessId = 200
    $global:Rows += $global:Cli
}
function global:Get-CimInstance {
    param([string]$ClassName, [string]$Filter, [string]$ErrorAction)
    if ($Filter -match '^ProcessId=(\d+)$') {
        $id = [int]$Matches[1]
        $row = $global:Rows | Where-Object { [int]$_.ProcessId -eq $id } | Select-Object -First 1
        if ($global:Scenario -eq 'pid_reuse' -and $id -eq 101) { $row = $row | Select-Object *; $row.CreationDate = 'reused-pid' }
        return $row
    }
    return $global:Rows
}
function global:Invoke-CimMethod {
    param($InputObject, [string]$MethodName, [string]$ErrorAction)
    $global:OwnerCalls++
    return [pscustomobject]@{ Sid=$InputObject.OwnerSid }
}
function global:Get-Item {
    param([string]$LiteralPath, [switch]$Force, [string]$ErrorAction)
    $attrs = [IO.FileAttributes]::Normal
    if ($global:Scenario -eq 'reparse' -and $LiteralPath -eq $global:CliPath) { $attrs = [IO.FileAttributes]::ReparsePoint }
    return [pscustomobject]@{ Attributes=$attrs }
}
function global:Get-AuthenticodeSignature {
    param([string]$LiteralPath, [string]$ErrorAction)
    $global:SignatureCalls++
    return [pscustomobject]@{ Status=$global:SignatureStatus; SignerCertificate=[pscustomobject]@{ Subject=$global:Subject } }
}
$helperResult = & '__HELPER__' -NativeRoot '__ROOT__'
$helperRecord = $null
if ($helperResult) { $helperRecord = $helperResult | ConvertFrom-Json }
[pscustomobject]@{ result=$helperRecord; owner_calls=$global:OwnerCalls; signature_calls=$global:SignatureCalls } | ConvertTo-Json -Compress | Write-Output
'''
                replacements = {"__CASE__": case, "__CLI2__": second_cli, "__CLI__": cli_exe,
                                "__DESKTOP__": desktop_exe, "__HELPER__": str(helper), "__ROOT__": native_root}
                for key, value in replacements.items():
                    fixture = fixture.replace(key, value.replace("'", "''"))
                with tempfile.TemporaryDirectory(prefix="petcrew-ps-fixture-") as temporary:
                    fixture_path = Path(temporary) / "fixture.ps1"
                    fixture_path.write_text(fixture, encoding="utf-8")
                    completed = subprocess.run(
                        [str(ps), "-NoLogo", "-NoProfile", "-NonInteractive", "-File", str(fixture_path)],
                        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                        timeout=10, shell=False, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
                        # Regression: Python can inherit PowerShell 7's module search path
                        # while the helper deliberately uses system Windows PowerShell.
                        env=dict(os.environ, PSModulePath=str(Path(os.environ["ProgramFiles"]) / "PowerShell/7/Modules")),
                    )
                self.assertLessEqual(len(completed.stdout), 4096)
                self.assertLessEqual(len(completed.stderr), 8192)
                if case in {"positive", "renderers"}:
                    self.assertEqual(completed.returncode, 0, (completed.stderr + completed.stdout).decode(errors="replace"))
                    self.assertTrue(completed.stdout.lstrip().startswith(b"{"), repr(completed.stdout))
                    envelope = json.loads(completed.stdout.decode("utf-8-sig"))
                    result = envelope["result"]
                    self.assertIsNotNone(result, repr(envelope))
                    self.assertEqual(result["executable"], cli_exe)
                    self.assertEqual(result["desktop_pid"], 200 if case == "renderers" else 100)
                    self.assertEqual(result["cli_pid"], 101)
                    self.assertEqual(envelope["owner_calls"], 2)
                    self.assertEqual(envelope["signature_calls"], 2)
                else:
                    self.assertEqual(completed.returncode, 0, (completed.stderr + completed.stdout).decode(errors="replace"))
                    envelope = json.loads(completed.stdout.decode("utf-8-sig"))
                    self.assertIsNone(envelope["result"])
        _, calls, kwargs = self.setup_runners()
        kwargs["environ"] = {"LOCALAPPDATA": LOCAL}
        self.assertIsNone(desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs))


if __name__ == "__main__":
    unittest.main()
