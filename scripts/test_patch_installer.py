import json
import os
import pty
import select
import shutil
import signal
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

from patch_installer import patch, patch_powershell, unpatch

INSTALLER = """set -u
PRINT_QUIET=0
say() {
    echo "$1"
}
install() {
    local _install_dir="$1"
    say "everything's installed!"
}
download_binary_and_run_installer() {
    install "$FAKE_BIN_DIR"
}
download_binary_and_run_installer "$@" || exit 1
"""

FAKE_CLI = """#!/bin/sh
echo "$1" >> "$FAKE_BIN_DIR/calls"
[ "$1" = whoami ] && exit "${FAKE_WHOAMI_EXIT:-3}"
exit 0
"""


def run_in_terminal(script, env, answer="\n"):
    pid, fd = pty.fork()
    if pid == 0:
        os.execve("/bin/sh", ["sh", str(script)], env)
    output = b""
    deadline = time.monotonic() + 12
    answered = False
    while True:
        if time.monotonic() > deadline:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
            raise AssertionError(f"Installer timed out: {output.decode()}")
        if not select.select([fd], [], [], 0.1)[0]:
            continue
        try:
            chunk = os.read(fd, 1024)
        except OSError:
            break
        if not chunk:
            break
        output += chunk
        if b"[y/N]" in output and not answered:
            os.write(fd, answer.encode())
            answered = True
    os.close(fd)
    _, status = os.waitpid(pid, 0)
    if status != 0:
        raise AssertionError(f"Installer failed: {output.decode()}")
    return output.decode()


class PatchInstallerTests(unittest.TestCase):
    def alias_install(
        self,
        answer="\n",
        profile="",
        repeat=False,
        prepare=None,
        inspect=None,
        terminal=True,
        quiet=False,
        resolve=True,
        configure_environment=None,
        **env,
    ):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cli = root / "cloudthinker"
            cli.write_text(FAKE_CLI)
            cli.chmod(0o755)
            rc = root / ".bashrc"
            prefix = f"export PATH='{directory}:/usr/bin:/bin'\n"
            rc.write_text(prefix + profile)
            script = root / "installer.sh"
            script.write_text(
                patch(INSTALLER.replace("PRINT_QUIET=0", f"PRINT_QUIET={int(quiet)}"))
            )
            environment = {
                "PATH": f"{directory}:/usr/bin:/bin",
                "HOME": directory,
                "SHELL": "/bin/bash",
                "FAKE_BIN_DIR": directory,
                "CLOUDTHINKER_CLI_SKIP_PREFLIGHT": "1",
                **env,
                **(configure_environment(root) if configure_environment else {}),
            }
            if prepare:
                prepare(root)
            if terminal:
                output = run_in_terminal(script, environment, answer)
            else:
                output = subprocess.run(
                    ["/bin/sh", str(script)],
                    env=environment,
                    capture_output=True,
                    text=True,
                    timeout=5,
                ).stdout
            if repeat:
                output += run_in_terminal(script, environment, answer)
            saved = rc.read_text().removeprefix(prefix) if rc.is_file() else ""
            if resolve:
                (root / ".hushlogin").touch()
            resolved = (
                subprocess.run(
                    ["/bin/bash", "-ic", "type ct"],
                    env=environment,
                    capture_output=True,
                    text=True,
                    timeout=5,
                ).stdout
                if resolve
                else ""
            )
            if inspect:
                inspect(root, environment)
            return output, saved, resolved

    def test_existing_command_is_preserved(self):
        def prepare(root):
            command = root / "ct"
            command.write_text("#!/bin/sh\necho existing\n")
            command.chmod(0o755)

        output, profile, _ = self.alias_install("y\n", prepare=prepare)
        self.assertEqual(profile, "")
        self.assertIn("already exists", output)
        self.assertNotIn("[y/N]", output)

    def test_bash_login_profiles_are_preserved_and_receive_the_alias(self):
        for filename in (".bash_profile", ".bash_login", ".profile"):

            def prepare(root, filename=filename):
                (root / filename).write_text("export ALIAS_INSTALL_TEST=1\n")

            def inspect(root, env, filename=filename):
                saved = (root / filename).read_text()
                self.assertIn("export ALIAS_INSTALL_TEST=1", saved)
                self.assertEqual(saved.count('alias ct="cloudthinker"'), 1)

            output, profile, _ = self.alias_install("y\n", prepare=prepare, inspect=inspect)
            self.assertIn("alias ct=", profile)
            self.assertIn("Added ct", output)

    def test_bash_login_profile_conflicts_are_preserved(self):
        def prepare(root):
            (root / ".bash_profile").write_text("alias ct='echo existing'\n")

        output, profile, _ = self.alias_install("y\n", prepare=prepare)
        self.assertEqual(profile, "")
        self.assertIn("already exists", output)

    def test_quiet_or_nonterminal_installs_do_not_prompt(self):
        for options in ({"quiet": True}, {"terminal": False}):
            output, profile, _ = self.alias_install("y\n", **options)
            self.assertEqual(profile, "")
            self.assertNotIn("[y/N]", output)

    def test_unsupported_or_missing_shell_does_not_block_login(self):
        for shell in ("/bin/sh", "/not-installed/bash"):
            output, profile, _ = self.alias_install("y\n", SHELL=shell)
            self.assertEqual(profile, "")
            self.assertIn("Run cloudthinker", output)
            self.assertNotIn("[y/N]", output)

    def test_profile_write_failure_keeps_installation_successful(self):
        def prepare(root):
            (root / ".bash_profile").mkdir()

        output, _, _ = self.alias_install("y\n", prepare=prepare)
        self.assertIn("Could not update", output)
        self.assertIn("Run cloudthinker", output)

    def test_a_stalled_shell_check_is_bounded(self):
        output, profile, _ = self.alias_install("y\n", profile="sleep 6\n", resolve=False)
        self.assertEqual(profile, "sleep 6\n")
        self.assertIn("Could not check your shell", output)
        self.assertIn("Run cloudthinker", output)

    def test_zsh_and_fish_aliases_work_with_custom_config_paths(self):
        shells = {
            "zsh": os.environ.get("TEST_ZSH_BIN") or shutil.which("zsh"),
            "fish": os.environ.get("TEST_FISH_BIN") or shutil.which("fish"),
        }
        for name, shell in shells.items():
            with self.subTest(shell=name):
                if not shell:
                    self.skipTest(f"{name} is not installed")

                def prepare(root, name=name):
                    custom = root / "custom"
                    custom.mkdir()
                    if name == "zsh":
                        (custom / ".zshrc").write_text("export ALIAS_INSTALL_TEST=1\n")
                        (root / ".zshenv").write_text('ZDOTDIR="$HOME/custom"\n')

                def inspect(root, env, name=name, shell=shell):
                    profile = root / "custom" / (".zshrc" if name == "zsh" else "fish/config.fish")
                    self.assertEqual(profile.read_text().count('alias ct="cloudthinker"'), 1)
                    result = subprocess.run(
                        [shell, "-ic", "type ct"],
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=5,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn("cloudthinker", result.stdout)

                def environment(root):
                    return {
                        "XDG_CONFIG_HOME": str(root / "custom"),
                        "LD_LIBRARY_PATH": os.environ.get("LD_LIBRARY_PATH", ""),
                        **(
                            {"fish_function_path": os.environ["fish_function_path"]}
                            if "fish_function_path" in os.environ
                            else {}
                        ),
                    }

                self.alias_install(
                    "y\n",
                    repeat=True,
                    prepare=prepare,
                    inspect=inspect,
                    SHELL=shell,
                    configure_environment=environment,
                )

    def test_accept_adds_a_working_persistent_alias_once(self):
        output, profile, resolved = self.alias_install("y\n", repeat=True)
        self.assertEqual(profile.count("alias ct="), 1)
        self.assertIn("cloudthinker", resolved)
        self.assertEqual(output.count("[y/N]"), 1)
        self.assertIn("Open a new terminal", output)

    def test_decline_and_default_are_remembered(self):
        for answer in ("n\n", "\n"):
            output, profile, resolved = self.alias_install(answer, repeat=True)
            self.assertEqual(profile, "")
            self.assertEqual(resolved, "")
            self.assertEqual(output.count("[y/N]"), 1)

    def test_existing_shell_alias_or_function_is_preserved(self):
        for profile in ("alias ct='echo existing'\n", "ct() { echo existing; }\n"):
            output, saved, _ = self.alias_install("y\n", profile=profile)
            self.assertEqual(saved, profile)
            self.assertIn("already exists", output)
            self.assertNotIn("[y/N]", output)

    def test_alias_setup_is_independent_of_login(self):
        for env in ({"CLOUDTHINKER_CLI_NO_LOGIN": "1"}, {"FAKE_WHOAMI_EXIT": "0"}):
            output, profile, _ = self.alias_install("yes\n", **env)
            self.assertIn("alias ct=", profile)
            self.assertIn("[y/N]", output)

    def test_unattended_installs_leave_profiles_alone(self):
        for env in ({"CI": "true"}, {"CARGO_DIST_FORCE_INSTALL_DIR": "/opt"}):
            output, profile, _ = self.alias_install("y\n", **env)
            self.assertEqual(profile, "")
            self.assertNotIn("[y/N]", output)

    def install(self, **env):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cli = root / "cloudthinker"
            cli.write_text(FAKE_CLI)
            cli.chmod(0o755)
            script = root / "installer.sh"
            script.write_text(patch(INSTALLER))
            output = run_in_terminal(
                script,
                {
                    "PATH": "/usr/bin:/bin",
                    "FAKE_BIN_DIR": directory,
                    "CLOUDTHINKER_CLI_SKIP_PREFLIGHT": "1",
                    **env,
                },
            )
            calls = root / "calls"
            calls = calls.read_text().split() if calls.exists() else []
            self.assertEqual(calls[:1], ["--version"])
            return calls[1:], output

    def preflight(
        self,
        uname="Linux\n5.15.0\nx86_64",
        ldd="ldd (GNU libc) 2.17",
        sw_vers=None,
        tools=("xz",),
        cli_exit=0,
        wget_exit=None,
        **env,
    ):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            system, release, machine = uname.split("\n")
            fakes = {
                "uname": f'case "$1" in -s) echo {system};; -r) echo {release};; -m) echo {machine};; esac\n',
                "ldd": f"echo '{ldd}'\n",
                "cloudthinker": f"exit {cli_exit}\n",
                **{tool: "exit 0\n" for tool in tools},
                **({"wget": f"exit {wget_exit}\n"} if wget_exit is not None else {}),
                **({"sw_vers": f"echo '{sw_vers}'\n"} if sw_vers is not None else {}),
            }
            tools_dir = root / "bin"
            tools_dir.mkdir()
            for name, body in fakes.items():
                fake = (root if name == "cloudthinker" else tools_dir) / name
                fake.write_text("#!/bin/sh\n" + body)
                fake.chmod(0o755)
            host_tools = ("sh", "sed", "head", "tr", "date", "printf", "cat", "mktemp", "rm", "sleep", "cut")
            for tool in host_tools + (() if wget_exit is not None else ("curl",)):
                found = shutil.which(tool)
                if found:
                    (tools_dir / tool).symlink_to(found)
            script = root / "installer.sh"
            script.write_text(patch(INSTALLER))
            result = subprocess.run(
                ["/bin/sh", str(script)],
                env={
                    "PATH": str(tools_dir),
                    "FAKE_BIN_DIR": directory,
                    "CI": "1",
                    "ARTIFACT_DOWNLOAD_URLS": "http://127.0.0.1:9",
                    "CLOUDTHINKER_URL": "http://127.0.0.1:9",
                    **env,
                },
                capture_output=True,
                text=True,
                timeout=60,
            )
            return result.returncode, result.stdout + result.stderr

    def test_preflight_stops_with_one_clear_line(self):
        cases = (
            ({"uname": "Linux\n2.6.32-754.el6\nx86_64"}, "older than 3.2"),
            ({"tools": ()}, "zypper install xz"),
            ({"uname": "Darwin\n19.6.0\narm64", "sw_vers": "10.15.7"}, "older than macOS 11"),
            ({"uname": "Darwin\n15.6.0\nx86_64", "sw_vers": "10.11.6"}, "older than macOS 10.12"),
            ({}, "Cannot connect to 127.0.0.1:9"),
        )
        for kwargs, message in cases:
            code, output = self.preflight(**kwargs)
            self.assertEqual(code, 1, output)
            self.assertIn(message, output)

    def test_preflight_reports_macos_and_wsl_cleanly(self):
        _, mac_out = self.preflight(
            uname="Darwin\n24.2.0\narm64",
            sw_vers="15.2",
            ARTIFACT_DOWNLOAD_URLS="",
            CLOUDTHINKER_URL="",
        )
        self.assertIn("checking this system: macOS 15.2 arm64, kernel 24.2.0", mac_out)

        _, wsl_out = self.preflight(
            uname="Linux\n5.15.153.1-microsoft-standard-WSL2\nx86_64",
            ARTIFACT_DOWNLOAD_URLS="",
            CLOUDTHINKER_URL="",
        )
        self.assertIn("checking this system: Linux x86_64 (WSL 2)", wsl_out)

    def test_powershell_patch_enables_tls12_proxy_preflight_and_non_admin_path(self):
        from patch_installer import (
            PS_DOWNLOAD_ERR_BLOCK,
            PS_DOWNLOAD_PROXY_LINE,
            PS_EXEC_POLICY_BLOCK,
            PS_INSTALLED_BLOCK,
            PS_PROXY_BLOCK,
            PS_TLS_BLOCK,
        )

        sample = "\n\n".join(
            [
                PS_PROXY_BLOCK,
                PS_DOWNLOAD_ERR_BLOCK,
                PS_DOWNLOAD_PROXY_LINE,
                PS_INSTALLED_BLOCK,
                PS_EXEC_POLICY_BLOCK,
                PS_TLS_BLOCK,
            ]
        )
        patched = patch_powershell(sample)
        self.assertIn("ServicePointManager]::SecurityProtocol", patched)
        self.assertIn("DefaultNetworkCredentials", patched)
        self.assertIn("CloudThinker-Preflight", patched)
        self.assertIn("CloudThinker-IsNoProxy", patched)
        self.assertIn("407", patched)
        self.assertIn("cloudthinker.exe", patched)
        self.assertIn('Could not download $asset (HTTP $code)', patched)
        self.assertIn('-DownloadPath $path', patched)
        self.assertNotIn("Set-ExecutionPolicy RemoteSigned", patched)
        with self.assertRaises(ValueError):
            patch_powershell(patched)
        with self.assertRaises(ValueError):
            patch_powershell("not a cargo-dist ps1")

    def test_wget_only_hosts_are_not_stopped_by_an_http_error(self):
        code, output = self.preflight(wget_exit=8)
        self.assertEqual(code, 0, output)
        self.assertNotIn("error:", output)
        code, output = self.preflight(wget_exit=4)
        self.assertEqual(code, 0, output)
        self.assertIn("warning: Could not confirm that 127.0.0.1 is reachable", output)

    def test_preflight_reports_the_system_and_redacts_the_proxy(self):
        _, output = self.preflight(HTTPS_PROXY="http://user:secret@10.0.0.1:3128")
        self.assertIn("checking this system: Linux x86_64, kernel 5.15.0", output)
        self.assertIn("libc: glibc 2.17", output)
        self.assertIn("proxy: http://***@10.0.0.1:3128", output)
        self.assertNotIn("secret", output)

    def test_a_noexec_install_dir_or_a_missing_path_says_what_to_do(self):
        code, output = self.preflight(cli_exit=126, CLOUDTHINKER_CLI_SKIP_PREFLIGHT="1")
        self.assertEqual(code, 1, output)
        self.assertIn("does not allow running programs", output)
        code, output = self.preflight(CLOUDTHINKER_CLI_SKIP_PREFLIGHT="1", NO_MODIFY_PATH="1")
        self.assertEqual(code, 0, output)
        self.assertIn("export PATH=", output)

    def test_a_broken_binary_reports_once_and_skips_login(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cli = root / "cloudthinker"
            cli.write_text(
                "#!/bin/sh\n"
                "[ \"$1\" = --version ] || touch \"$FAKE_BIN_DIR/unexpected\"\n"
                "echo '/private/install/path: GLIBC_2.34 not found' >&2\n"
                "exit 127\n"
            )
            cli.chmod(0o755)
            curl = root / "curl"
            curl.write_text(
                "#!/bin/sh\n"
                "while [ \"$#\" -gt 1 ]; do\n"
                "  if [ \"$1\" = --data-binary ]; then shift; printf '%s' \"$1\" >> \"$FAKE_BIN_DIR/report\"; fi\n"
                "  shift\n"
                "done\n"
                "printf '%s' \"$1\" > \"$FAKE_BIN_DIR/endpoint\"\n"
            )
            curl.chmod(0o755)
            installer = root / "installer.sh"
            installer.write_text(patch(INSTALLER))
            env = {
                "PATH": f"{root}:/usr/bin:/bin",
                "FAKE_BIN_DIR": directory,
                "CLOUDTHINKER_CLI_SKIP_PREFLIGHT": "1",
                "CLOUDTHINKER_URL": "https://dev.cloudthinker.io",
            }
            for opted_out in ("0", "1"):
                result = subprocess.run(
                    ["/bin/sh", str(installer)],
                    env={**env, "CLOUDTHINKER_CLI_NO_REPORTS": opted_out},
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                self.assertEqual(result.returncode, 1, result)
                self.assertNotIn("everything's installed", result.stdout)
                self.assertEqual(len(result.stderr.splitlines()), 1, result.stderr)
                self.assertIn("GLIBC_2.34 not found", result.stderr)
                self.assertFalse((root / "unexpected").exists())
                payload = root / "report"
                if opted_out == "1":
                    self.assertFalse(payload.exists())
                    continue
                self.assertEqual(
                    (root / "endpoint").read_text(),
                    "https://dev.cloudthinker.io/api/v1/client-events/cli-report",
                )
                body = json.loads(payload.read_text())
                self.assertEqual(body["kind"], "install")
                self.assertEqual(body["error"], ["GLIBC_2.34 not found"])
                self.assertEqual(body["run"]["exit_code"], 127)
                payload.unlink()

    def test_a_fresh_install_opens_the_login(self):
        calls, output = self.install()

        self.assertEqual(calls, ["whoami", "login"])
        self.assertIn("Run cloudthinker to start the agent.", output)

    def test_an_update_or_an_existing_login_skips_it(self):
        for env in (
            {"CARGO_DIST_FORCE_INSTALL_DIR": "/opt"},
            {"CI": "true"},
            {"CLOUDTHINKER_CLI_NO_LOGIN": "1"},
        ):
            self.assertEqual(self.install(**env)[0], [], env)
        self.assertEqual(self.install(FAKE_WHOAMI_EXIT="0")[0], ["whoami"])

    def test_a_failed_install_says_how_to_get_help(self):
        with tempfile.TemporaryDirectory() as directory:
            script = Path(directory) / "installer.sh"
            failing = INSTALLER.replace('install "$FAKE_BIN_DIR"', "return 1")
            script.write_text(patch(failing))
            result = subprocess.run(
                ["/bin/sh", str(script)],
                env={"PATH": "/usr/bin:/bin", "CLOUDTHINKER_CLI_SKIP_PREFLIGHT": "1"},
                capture_output=True,
                text=True,
                timeout=10,
            )
        self.assertEqual(result.returncode, 1)
        self.assertIn("send the output to support@cloudthinker.io", result.stderr)

    def test_unpatch_restores_the_stock_installer(self):
        stock = unpatch(patch(INSTALLER))
        self.assertNotIn("cloudthinker_first_run", stock)
        self.assertEqual(patch(stock), patch(unpatch(patch(stock))))
        self.assertEqual(unpatch(INSTALLER), INSTALLER)

    def test_a_changed_installer_fails_the_patch(self):
        with self.assertRaises(ValueError):
            patch(INSTALLER.replace("everything's installed!", "done"))
        with self.assertRaises(ValueError):
            patch(patch(INSTALLER))


if __name__ == "__main__":
    unittest.main()
