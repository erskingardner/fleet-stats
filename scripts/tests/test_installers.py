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
        replacements = {
            "/usr/bin/uuidgen": "echo TEST-ID",
            "/usr/bin/codesign": '[ -d "$4" ]',
            "/usr/bin/ditto": '[ "$FAIL" != copy ] && cp -R "$1" "$2"',
            "/bin/mv": '''
                case "$1:$FAIL" in *.incoming-*:move) exit 1 ;; esac
                exec /bin/mv "$@"''',
            "/usr/bin/pkill": "exit 0",
            "/usr/bin/open": '''
                if [ "$1" = -n ]; then
                    test -f "$2.previous-$5/old"
                    test -f "$2/new"
                    [ "$FAIL" != launch ] || exit 1
                    [ "$FAIL" = timeout ] || touch "$TMPDIR/fleetstats-ready-$5"
                else
                    test -f "$1/old"
                    touch "$TMPDIR/reopened"
                fi''',
        }
        for command, body in replacements.items():
            self.assertIn(command, script)
            script = script.replace(command, self.mock(Path(command).name, body))
        (self.root / "apply.sh").write_text(script)
        staged = self.root / "staging" / "FleetStats.app"
        staged.mkdir(parents=True)
        (staged / "new").touch()
        for failure in ("copy", "move", "launch", "timeout", ""):
            with self.subTest(failure=failure):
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
                    [ "$FAIL" != stop ] || exit 1
                    [ "$FAIL" = busy ] || echo inactive > state ;;
                enable)
                    if [ "$FAIL" = activating ]; then echo activating > state; exit 1; fi
                    echo active > state ;;
                start) echo active > state ;;
                daemon-reload|disable) ;;
                *) exit 2 ;;
            esac''')
        self.mock("curl", '''
            [ "$FAIL" != readiness ] || exit 1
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
        for failure in ("stop", "busy", "activating", "readiness", ""):
            with self.subTest(failure=failure):
                calls.write_text("")
                (self.root / "state").write_text("active\n")
                binary.write_text("previous")
                config.write_text('bind = "tailscale:9470"\n')
                unit.write_text("previous unit")
                self.invoke("install-linux.sh", new, failure=failure)
                self.assertEqual(binary.read_text(), "previous" if failure else new.read_text())
                self.assertEqual((self.root / "state").read_text(), "active\n")
                if failure:
                    self.assertEqual(unit.read_text(), "previous unit")
                    if failure in ("activating", "readiness"):
                        self.assertEqual(calls.read_text().splitlines().count("stop fleetd.service"), 2)
                else:
                    actions = calls.read_text().splitlines()
                    self.assertEqual(actions.count("enable --now fleetd.service"), 1)
                    self.assertEqual(actions.count("stop fleetd.service"), 1)
                    self.assertFalse(any(action.startswith(("start", "restart")) for action in actions))


if __name__ == "__main__":
    unittest.main()
