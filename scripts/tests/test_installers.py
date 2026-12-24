"""Exercise file replacement in a temporary tree, without running a real service or app."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parents[1]


class InstallTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.bin = self.root / "mocks"
        self.bin.mkdir()
        self.env = dict(PATH=f"{self.bin}:/usr/bin:/bin", TMPDIR=str(self.root))
        self.mock("sleep", "exit 0")

    def mock(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
        path.chmod(0o755)
        return str(path)

    def invoke(self, script, *args, failure):
        result = subprocess.run(
            ["/bin/sh", script, *args], cwd=self.root, timeout=10,
            env=dict(self.env, FAIL=failure), capture_output=True, text=True,
        )
        self.assertEqual(result.returncode == 0, not failure, result.stderr)
        return result

    def test_bundle_replacement(self):
        # Exercise argv quoting and same-volume moves with real directories.
        script = (SCRIPTS / "apply-macos-update.sh").read_text()
        # A shell can set TMPDIR independently of the app launched by LaunchServices.
        self.env["TMPDIR"] = str(self.root / "shell")
        (self.root / "shell").mkdir()
        self.env["APP_TMP"] = str(self.root / "desktop")
        (self.root / "desktop").mkdir()
        replacements = {
            "/usr/bin/getconf": 'test "$1" = DARWIN_USER_TEMP_DIR && echo "$APP_TMP/"',
            "/usr/bin/uuidgen": "echo TEST-ID",
            "/usr/bin/codesign": '[ -d "$4" ] && [ ! -f "$4/damaged" ]',
            "/usr/bin/ditto": '[ "$FAIL" != copy ] && cp -R "$1" "$2"',
            "/bin/mv": '''
                case "$1:$FAIL" in *.incoming-*:move) exit 1 ;; esac
                exec /bin/mv "$@"''',
            "/usr/bin/pkill": "exit 0",
            "/usr/bin/osascript": """
                # The password dialog for deleting the backup was cancelled.
                case "$2" in '/bin/rm -rf '*) exit 1 ;; esac
                shift
                command=$1
                shift
                exec /bin/sh -ec "$command" swap "$@"
            """,
            "/usr/bin/open": '''
                if [ "$1" = -n ]; then
                    test -f "$2.previous-$5/old"
                    test -f "$2/new"
                    [ "$FAIL" != launch ] || exit 1
                    [ "$FAIL" = timeout ] || touch "$APP_TMP/fleetstats-ready-$5"
                else
                    test -f "$1/old"
                    touch "$PWD/reopened"
                fi''',
        }
        for command, body in replacements.items():
            self.assertIn(command, script)
            script = script.replace(command, self.mock(Path(command).name, body))
        (self.root / "apply.sh").write_text(script)
        for failure in ("copy", "move", "signature", "launch", "timeout", ""):
            with self.subTest(failure=failure):
                work = self.root / f"fleetstats-update-{failure or 'ok'}"
                staged = work / "FleetStats.app"
                staged.mkdir(parents=True)
                (staged / "new").touch()
                (work / "FleetStats.dmg").touch()
                if failure == "signature":
                    (staged / "damaged").touch()
                target = self.root / f"User's Apps {failure}.app"
                target.mkdir()
                (target / "old").touch()
                reopened = self.root / "reopened"
                reopened.unlink(missing_ok=True)
                self.invoke("apply.sh", "0", staged,
                            target, "user", failure=failure)
                self.assertTrue((target / ("old" if failure else "new")).is_file())
                self.assertEqual(reopened.exists(), bool(failure))
                self.assertFalse(list(self.root.glob("*.app.*-TEST-ID")))
                self.assertFalse(work.exists())

        target = self.root / "Admin Apps.app"
        target.mkdir()
        (target / "old").touch()
        work = self.root / "fleetstats-update-test"
        staged = work / "FleetStats.app"
        staged.mkdir(parents=True)
        (staged / "new").touch()
        self.invoke("apply.sh", "0", staged, target, "admin", failure="")
        self.assertTrue((target / "new").exists())
        self.assertTrue((self.root / "Admin Apps.app.previous-TEST-ID/old").exists())
        self.assertFalse(work.exists())

        # A broken installation can be repaired, but never relaunched on rollback.
        for failure in ("launch", ""):
            with self.subTest(repair=failure):
                target = self.root / f"Damaged {failure}.app"
                target.mkdir()
                (target / "old").touch()
                (target / "damaged").touch()
                staged = self.root / "cli" / "FleetStats.app"
                staged.mkdir(parents=True, exist_ok=True)
                (staged / "new").touch()
                self.invoke("apply.sh", "0", staged, target, "user", failure=failure)
                self.assertTrue((target / ("old" if failure else "new")).exists())
                self.assertFalse((self.root / "reopened").exists())
                self.assertTrue(staged.exists())

    def test_service_replacement(self):
        # Redirect all installation paths, including the unit and configuration.
        script = (SCRIPTS / "install.sh").read_text()
        for path in ("/usr/local/bin", "/var/lib/fleetd", "/etc/fleetd", "/etc/systemd"):
            self.assertIn(path, script)
            script = script.replace(path, str(self.root) + path)
        (self.root / "install.sh").write_text(script)
        (self.root / "install-linux.sh").write_text((SCRIPTS / "install-linux.sh").read_text())
        self.mock("uname", 'if [ "$1" = -s ]; then echo Linux; else echo x86_64; fi')
        self.mock("id", "echo 0")
        self.mock("chown", "exit 0")
        self.mock("tailscale", "echo 100.64.1.1")
        self.mock("systemctl", '''
            echo "$*" >> calls
            case "$1" in
                show) cat state ;;
                is-active) grep -q '^active$' state ;;
                stop)
                    if [ "$FAIL" = shutdown-error ]; then echo failed > state; exit 0; fi
                    [ "$FAIL" != stop ] || exit 1
                    if [ "$FAIL" = still-running ] && [ -f attempted ]; then exit 1; fi
                    if [ "$FAIL" = rollback-stop ] && [ -f attempted ]; then
                        echo inactive > state
                        exit 1
                    fi
                    [ "$FAIL" = busy ] || echo inactive > state ;;
                enable)
                    touch attempted
                    if [ "$FAIL" = activating ]; then echo activating > state; exit 1; fi
                    echo active > state ;;
                start) echo active > state ;;
                daemon-reload) [ "$FAIL" != reload ] || exit 1 ;;
                disable) ;;
                *) exit 2 ;;
            esac''')
        self.mock("curl", '''
            case "$FAIL" in readiness|rollback-stop|still-running) exit 1 ;; esac
            grep -q 'Authorization: Bearer test-token' || exit 2
            echo '{"status":"ok"}' ''')
        binary = self.root / "usr/local/bin/fleetd"
        config = self.root / "etc/fleetd/config.toml"
        unit = self.root / "etc/systemd/system/fleetd.service"
        for path in (binary, config, unit):
            path.parent.mkdir(parents=True)
        new = self.root / "new"
        new.write_text('#!/bin/sh\necho test-token\n')
        calls = self.root / "calls"
        for failure in ("stop", "busy", "shutdown-error", "activating", "readiness",
                        "rollback-stop", "reload", "", "still-running"):
            with self.subTest(failure=failure):
                (self.root / "attempted").unlink(missing_ok=True)
                calls.write_text("")
                (self.root / "state").write_text("active\n")
                binary.write_text("previous")
                config.write_text('bind = "tailscale:9470"\n')
                unit.write_text("previous unit")
                result = self.invoke("install-linux.sh", new, failure=failure)
                stages = list(binary.parent.glob(".fleetd.*"))
                if failure == "shutdown-error":
                    self.assertIn("systemctl stop fleetd.service", result.stderr)
                    self.assertIn("history", result.stderr)
                if failure == "still-running":
                    self.assertIn("Cannot confirm fleetd stopped", result.stderr)
                    self.assertEqual(binary.read_text(), new.read_text())
                    self.assertEqual(len(stages), 1)
                    self.assertEqual((stages[0] / "previous").read_text(), "previous")
                    self.assertEqual((stages[0] / "unit").read_text(), "previous unit")
                    continue
                self.assertFalse(stages)
                self.assertEqual(binary.read_text(), "previous" if failure else new.read_text())
                self.assertEqual((self.root / "state").read_text(), "active\n")
                if failure:
                    self.assertEqual(unit.read_text(), "previous unit")
                    self.assertEqual(config.read_text(), 'bind = "tailscale:9470"\n')
                    if failure in ("activating", "readiness", "rollback-stop"):
                        self.assertEqual(calls.read_text().splitlines().count("stop fleetd.service"), 2)
                else:
                    actions = calls.read_text().splitlines()
                    self.assertEqual(actions.count("enable --now fleetd.service"), 1)
                    self.assertEqual(actions.count("stop fleetd.service"), 1)
                    self.assertFalse(any(action.startswith(("start", "restart")) for action in actions))


if __name__ == "__main__":
    unittest.main()
