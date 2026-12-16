"""Linux checks in `freefall doctor` and the brain's Linux fallbacks.

Every probe is replaced, so these run offline on any OS and need no display,
PipeWire, D-Bus or microphone.
"""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from freefall import cli, platforms
from freefall.act import backend as act_backend
from freefall.audio import local_speech
from freefall.capture import backends as capture_backends
from freefall.capture import displays
from freefall.config import Config

RUNTIME = "/run/user/1000"
WAYLAND_ENV = {
    "XDG_SESSION_TYPE": "wayland",
    "WAYLAND_DISPLAY": "wayland-0",
    "XDG_RUNTIME_DIR": RUNTIME,
    "DBUS_SESSION_BUS_ADDRESS": "unix:path=" + RUNTIME + "/bus",
}
X11_ENV = {"XDG_SESSION_TYPE": "x11", "DISPLAY": ":0", "XDG_RUNTIME_DIR": RUNTIME}


def checks(env, paths=(), found=(), modules=()):
    return {
        name: (status, why)
        for name, status, why in cli._perm_checks_linux(
            env=env,
            exists=lambda p: p in paths,
            which=lambda name: f"/usr/bin/{name}" if name in found else None,
            has_module=lambda name: name in modules,
        )
    }


@pytest.mark.parametrize(
    ("env", "kind"),
    [
        ({"XDG_SESSION_TYPE": "wayland"}, "wayland"),
        ({"XDG_SESSION_TYPE": "X11"}, "x11"),
        ({"WAYLAND_DISPLAY": "wayland-1", "DISPLAY": ":0"}, "wayland"),
        ({"DISPLAY": ":1"}, "x11"),
        ({"XDG_SESSION_TYPE": "tty"}, None),
        ({}, None),
    ],
)
def test_session_type(env, kind):
    assert cli.linux_session_type(env) == kind


def test_a_complete_wayland_desktop_is_all_ok():
    rows = checks(
        WAYLAND_ENV,
        paths={RUNTIME + "/pipewire-0", "/usr/libexec/xdg-desktop-portal", "/usr/libexec/at-spi-bus-launcher"},
        found={"freefall-linux"},
        modules={"sounddevice"},
    )
    assert rows["Display session"] == ("ok", "wayland")
    for name in ("D-Bus session", "PipeWire", "Desktop portal", "AT-SPI", "Linux client", "Microphone"):
        assert rows[name][0] == "ok", name
    fixes = cli.doctor_fixes(
        list((n, s, w) for n, (s, w) in rows.items()), {"openrouter"}, set(), Config(provider="fake:demo")
    )
    assert fixes == []


def test_a_bare_wayland_session_names_every_missing_piece():
    env = {"XDG_SESSION_TYPE": "wayland", "WAYLAND_DISPLAY": "wayland-0", "XDG_RUNTIME_DIR": RUNTIME}
    rows = checks(env)
    assert rows["D-Bus session"][0] == "MISSING"
    assert rows["PipeWire"][0] == "MISSING"
    assert rows["Desktop portal"][0] == "MISSING"
    assert rows["AT-SPI"][0] == "not found"
    assert rows["Linux client"][0] == "not found"
    assert rows["Microphone"][0] == "not checked"
    perms = [(n, s, w) for n, (s, w) in rows.items()]
    fixes = cli.doctor_fixes(perms, {"openrouter"}, set(), Config())
    text = "\n".join(fixes)
    for name in ("D-Bus session", "PipeWire", "Desktop portal", "Linux client"):
        assert name in text, name
    assert not any(f.startswith("AT-SPI") for f in fixes), "optional: no fix asked for"
    # Linux fixes never send the user to macOS System Settings.
    assert "System Settings" not in text and "x-apple" not in text


def test_the_bus_socket_counts_when_the_variable_is_unset():
    env = {"XDG_SESSION_TYPE": "x11", "DISPLAY": ":0", "XDG_RUNTIME_DIR": RUNTIME}
    assert checks(env, paths={RUNTIME + "/bus"})["D-Bus session"][0] == "ok"
    assert checks(env)["D-Bus session"][0] == "MISSING"


def test_x11_does_not_need_pipewire_or_the_portal():
    rows = checks(X11_ENV, found={"freefall-linux"})
    assert rows["Display session"] == ("ok", "x11")
    assert rows["PipeWire"][0] == "not found"
    assert "Desktop portal" not in rows
    fixes = cli.doctor_fixes([(n, s, w) for n, (s, w) in rows.items()], {"openrouter"}, set(), Config())
    assert not any("PipeWire" in f for f in fixes)


def test_no_desktop_session_is_missing():
    rows = checks({})
    assert rows["Display session"][0] == "MISSING"


def test_the_client_path_can_come_from_the_environment():
    env = dict(X11_ENV, FREEFALL_LINUX_BIN="/opt/freefall/freefall-linux")
    assert checks(env)["Linux client"][0] == "ok"


def test_checks_never_print_environment_values():
    secret = "unix:path=/run/user/1000/bus,guid=0123456789abcdef"
    env = dict(WAYLAND_ENV, DBUS_SESSION_BUS_ADDRESS=secret, AT_SPI_BUS_ADDRESS=secret)
    for status, why in checks(env).values():
        assert secret not in status and secret not in why


def test_no_model_fix_on_linux_does_not_mention_the_mac_app(monkeypatch):
    monkeypatch.setattr(cli, "sys", SimpleNamespace(platform="linux", stderr=None, stdout=None))
    fixes = cli.doctor_fixes([], set(), set(), Config())
    assert len(fixes) == 1 and "No model is reachable" in fixes[0]
    assert "Freefall.app" not in fixes[0]


def test_perm_checks_dispatch_to_linux(monkeypatch):
    monkeypatch.setattr(cli, "sys", SimpleNamespace(platform="linux"))
    monkeypatch.setattr(cli, "_perm_checks_linux", lambda: [("Display session", "ok", "x11")])
    assert cli._perm_checks() == [("Display session", "ok", "x11")]


def test_local_platform_is_linux_on_linux(monkeypatch):
    monkeypatch.setattr(platforms, "sys", SimpleNamespace(platform="linux"))
    assert platforms.local_platform() == "linux"
    assert platforms.resolve_platform(None) == "linux"
    monkeypatch.setattr(platforms, "sys", SimpleNamespace(platform="freebsd14"))
    assert platforms.local_platform() == "macos"


# ----------------------------------------------------------- capture and input


def test_wayland_capture_refuses_with_the_client_hint(monkeypatch):
    with pytest.raises(RuntimeError, match="freefall-linux"):
        displays.linux_x11_only({"XDG_SESSION_TYPE": "wayland", "DISPLAY": ":0"})
    with pytest.raises(RuntimeError, match="freefall-linux"):
        displays.linux_x11_only({"WAYLAND_DISPLAY": "wayland-0", "DISPLAY": ":0"})
    with pytest.raises(RuntimeError, match="DISPLAY"):
        displays.linux_x11_only({})
    displays.linux_x11_only({"XDG_SESSION_TYPE": "x11", "DISPLAY": ":0", "WAYLAND_DISPLAY": "wayland-0"})


def test_x11_displays_come_from_mss_monitors():
    monitors = [
        {"left": 0, "top": 0, "width": 4480, "height": 1440},  # the whole desktop
        {"left": 0, "top": 0, "width": 2560, "height": 1440},
        {"left": 2560, "top": 200, "width": 1920, "height": 1080},
    ]
    got = displays._list_displays_x11(monitors)
    assert [(d.display_id, d.is_main, d.x, d.width_pt, d.scale) for d in got] == [
        (1, True, 0.0, 2560.0, 1.0),
        (2, False, 2560.0, 1920.0, 1.0),
    ]
    assert displays.display_at(3000, 500, got).display_id == 2


def test_capture_backend_on_wayland_is_a_clear_capture_error(monkeypatch):
    monkeypatch.setattr(capture_backends, "sys", SimpleNamespace(platform="linux"))
    monkeypatch.setenv("XDG_SESSION_TYPE", "wayland")
    monkeypatch.setenv("WAYLAND_DISPLAY", "wayland-0")
    with pytest.raises(capture_backends.CaptureError, match="freefall-linux"):
        capture_backends.make_backend()
    with pytest.raises(capture_backends.CaptureError, match="macOS"):
        capture_backends.make_backend(exclude_bundle_ids=["com.example.app"])
    with pytest.raises(capture_backends.CaptureError, match="sck is macOS-only"):
        capture_backends.make_backend("sck")


def test_live_input_on_linux_is_refused_without_quartz(monkeypatch):
    monkeypatch.setattr(act_backend, "sys", SimpleNamespace(platform="linux"))
    with pytest.raises(RuntimeError, match="freefall-linux"):
        act_backend.make_input_backend(live=True)
    assert act_backend.make_input_backend(live=False).__class__.__name__ == "DryRunBackend"


def test_the_input_monitor_reports_instead_of_crashing_on_linux(monkeypatch):
    from freefall.act import interrupt
    from freefall.safety.killswitch import KillSwitch

    monkeypatch.setattr(interrupt, "sys", SimpleNamespace(platform="linux"))
    mon = interrupt.UserInputMonitor(KillSwitch()).start()
    assert mon.error and "freefall-linux" in mon.error and "Quartz" not in mon.error
    mon.stop()


def test_cli_refuses_live_on_linux_before_anything_starts(monkeypatch, capsys):
    monkeypatch.setattr(cli, "sys", SimpleNamespace(platform="linux", stdout=None, stderr=None))
    args = cli.build_parser().parse_args(["run", "--live", "--provider", "openrouter:x/y", "--text", "hi"])
    assert cli.cmd_run(args) == 2
    assert "freefall-linux" in capsys.readouterr().out


# ------------------------------------------------------------- on-device speech


def test_handy_models_are_found_in_xdg_data_home(monkeypatch, tmp_path):
    monkeypatch.setattr(local_speech, "sys", SimpleNamespace(platform="linux"))
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))
    assert local_speech.other_copies() == [tmp_path / "com.pais.handy/models"]
    for unset in ("relative/ignored", ""):  # the spec says: ignore a relative path
        monkeypatch.setenv("XDG_DATA_HOME", unset)
        assert local_speech.other_copies()[0].parts[-4:] == (".local", "share", "com.pais.handy", "models")


def test_language_reads_the_linux_language_list(monkeypatch):
    monkeypatch.setattr(local_speech, "sys", SimpleNamespace(platform="linux"))
    monkeypatch.delenv("FREEFALL_SPEECH_LANGUAGE", raising=False)
    monkeypatch.setenv("LANGUAGE", "de_DE:en")
    monkeypatch.setenv("LANG", "C.UTF-8")
    assert local_speech.language(("en", "de")) == "de"


def test_interpreter_line_names_the_appimage_runtime(tmp_path):
    from freefall.cli import interpreter_line

    (tmp_path / "AppRun").write_text("#!/bin/sh\n")
    prefix = str(tmp_path / "python")
    line = interpreter_line(f"{prefix}/bin/python3", prefix, prefix)
    assert "bundled in the Freefall AppImage or .deb" in line
    assert "not bundled" not in line
