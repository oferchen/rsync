"""The packaged service files must give a daemon that runs and serves.

The systemd unit used to start `oc-rsync --daemon` without `--no-detach`: the
daemon went into the background, its first process ended, and systemd stopped
the service (issue #9929). Its capability set also lacked what the daemon needs
to change to the user of a module, so every module was refused. Neither shows in
a test that starts the daemon itself, so these tests read the files.
"""

import os
import shlex
import unittest

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
UNIT = os.path.join(REPO_ROOT, "packaging", "systemd", "oc-rsyncd.service")
OPENRC = os.path.join(REPO_ROOT, "packaging", "alpine", "oc-rsyncd.initd")

# What a daemon started by root uses to bind port 873, to chroot, to change to
# the user of a module, and to serve a module with `uid = 0`.
NEEDED_CAPABILITIES = {
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_CHROOT",
    "CAP_SETUID",
    "CAP_SETGID",
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
}

# Settings that change what a module serves, with the reason. rsync's own unit
# sets none of them.
CHANGES_MODULES = {
    "ProtectHome": "a module below /home or /root is empty or read-only",
    "PrivateTmp": "a module below /tmp or /var/tmp is empty",
    "ProtectKernelModules": "/usr/lib/modules is missing from a module above it",
    "UMask": "new files get another mode without --perms",
}
OFF = {"", "no", "off", "false", "0"}


def service_settings(text):
    """The values of each setting of [Service], in the order given."""
    settings = {}
    section = None
    for line in text.replace("\\\n", " ").splitlines():
        line = line.strip()
        if not line or line[0] in "#;":
            continue
        if line.startswith("["):
            section = line
        elif section == "[Service]":
            name, _, value = line.partition("=")
            settings.setdefault(name.strip(), []).append(value.strip())
    return settings


def missing_capabilities(values):
    """What the lines of CapabilityBoundingSet= take away of the needed ones."""
    kept = None
    for value in values:
        names = set(value.lstrip("~").split())
        if value.startswith("~"):
            kept = (NEEDED_CAPABILITIES if kept is None else kept) - names
        elif not names:
            kept = set()
        else:
            kept = (kept or set()) | names
    return set() if kept is None else NEEDED_CAPABILITIES - kept


def unit_problems(text):
    """What keeps the daemon of the unit `text` from running or serving."""
    settings = service_settings(text)
    problems = []
    command = shlex.split(settings.get("ExecStart", [""])[-1])
    if "--daemon" not in command:
        problems.append("ExecStart does not start a daemon")
    if settings.get("Type", ["simple"])[-1] == "forking":
        problems.append("Type=forking does not fit --no-detach")
    detach = [word for word in command if word in ("--detach", "--no-detach")]
    if detach[-1:] != ["--no-detach"]:
        problems.append("ExecStart lets the daemon detach")
    missing = missing_capabilities(settings.get("CapabilityBoundingSet", []))
    if missing:
        problems.append(f"CapabilityBoundingSet lacks {' '.join(sorted(missing))}")
    for name, reason in CHANGES_MODULES.items():
        if settings.get(name, [""])[-1].lower() not in OFF:
            problems.append(f"{name}: {reason}")
    return problems


class SystemdUnit(unittest.TestCase):
    def setUp(self):
        with open(UNIT, encoding="utf-8") as unit:
            self.text = unit.read()

    def with_line(self, line):
        return self.text.replace("[Service]\n", f"[Service]\n{line}\n", 1)

    def test_the_unit_runs_and_serves(self):
        self.assertEqual(unit_problems(self.text), [])

    def test_it_has_the_protections_of_rsyncs_unit(self):
        # rsync 3.5.3, packaging/systemd/rsync.service.
        settings = service_settings(self.text)
        for name, value in {
            "ProtectSystem": "full",
            "PrivateDevices": "on",
            "NoNewPrivileges": "on",
        }.items():
            self.assertEqual(settings.get(name), [value], name)

    def test_a_detaching_daemon_is_found(self):
        without = self.text.replace(" --no-detach ", " ")
        overridden = self.text.replace(" --no-detach ", " --no-detach --detach ")
        for text in (without, overridden):
            self.assertNotEqual(text, self.text)
            self.assertEqual(unit_problems(text), ["ExecStart lets the daemon detach"])

    def test_a_capability_set_that_is_too_small_is_found(self):
        everything = " ".join(sorted(NEEDED_CAPABILITIES))
        for value, missing in {
            "CAP_CHOWN CAP_DAC_OVERRIDE CAP_FOWNER CAP_FSETID CAP_MKNOD "
            "CAP_NET_BIND_SERVICE": "CAP_DAC_READ_SEARCH CAP_SETGID CAP_SETUID CAP_SYS_CHROOT",
            "~CAP_SETUID CAP_SYS_ADMIN": "CAP_SETUID",
            "": everything,
        }.items():
            text = self.with_line(f"CapabilityBoundingSet={value}")
            self.assertEqual(unit_problems(text), [f"CapabilityBoundingSet lacks {missing}"])
        for value in (everything, "~CAP_SYS_ADMIN"):
            text = self.with_line(f"CapabilityBoundingSet={value}")
            self.assertEqual(unit_problems(text), [], value)

    def test_a_setting_that_changes_the_modules_is_found(self):
        for name, value in {
            "ProtectHome": "read-only",
            "PrivateTmp": "true",
            "ProtectKernelModules": "true",
            "UMask": "0077",
        }.items():
            problems = unit_problems(self.with_line(f"{name}={value}"))
            self.assertEqual(problems, [f"{name}: {CHANGES_MODULES[name]}"])
        self.assertEqual(unit_problems(self.with_line("ProtectHome=off")), [])


class OpenRcScript(unittest.TestCase):
    def test_the_daemon_stays_in_the_foreground(self):
        # `command_background` puts it into the background and writes the pid
        # file, which would name a process that has ended.
        with open(OPENRC, encoding="utf-8") as script:
            text = script.read()
        self.assertIn("command_background=true", text)
        self.assertRegex(text, r'(?m)^command_args="[^"]*--no-detach')


if __name__ == "__main__":
    unittest.main()
