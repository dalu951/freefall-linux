"""Own-use recorder: which events become steps, what is never stored. Fake accessibles, no AT-SPI."""

import json

from freefall import own_use as ou


class FakeAtspi:
    class StateType:
        EDITABLE, SHOWING, VISIBLE, FOCUSED, CHECKED, SELECTED, EXPANDED, SENSITIVE = range(8)


class States:
    def __init__(self, names):
        self.names = names

    def contains(self, st):
        order = ["editable", "showing", "visible", "focused", "checked", "selected", "expanded", "sensitive"]
        return order[st] in self.names


class Acc:
    def __init__(self, role, name, states=("showing", "visible"), children=(), app="formular-test"):
        self.role, self.name, self.states, self.children, self.app = role, name, set(states), list(children), app
        self.parent = None
        for c in self.children:
            c.parent = self

    def get_role_name(self):
        return self.role

    def get_name(self):
        return self.name

    def get_state_set(self):
        return States(self.states)

    def get_parent(self):
        return self.parent

    def get_child_count(self):
        return len(self.children)

    def get_child_at_index(self, i):
        return self.children[i]

    def get_application(self):
        return Acc("application", self.app)


def window(app="formular-test"):
    field = Acc("text", "Vorname", ("showing", "editable", "focused"), app=app)
    pw = Acc("password text", "Passwort", ("showing", "editable"), app=app)
    save = Acc("push button", "Speichern", ("showing", "focused"), app=app)
    hidden = Acc("push button", "Versteckt", (), app=app)
    w = Acc("frame", "Formular-Test", children=[field, pw, save, hidden], app=app)
    return w, field, pw, save


def recorder(tmp_path, exclude=None):
    store = ou.Store(tmp_path)
    return ou.Recorder(store, exclude if exclude is not None else set(ou.DEFAULT_EXCLUDE), FakeAtspi), store


def lines(store):
    return [json.loads(x) for f in sorted(store.dir.glob("*.jsonl")) for x in f.read_text().splitlines()]


def test_click_and_typing_become_steps_with_the_window_elements(tmp_path):
    rec, store = recorder(tmp_path)
    _, field, _, save = window()
    rec.on_event("object:text-changed:insert", field, now=100)
    rec.on_event("object:text-changed:insert", field, now=101)  # more keys: same step
    rec.on_event("object:state-changed:focused", save, now=103)
    got = lines(store)
    assert [r["step"] for r in got] == ['type into "Vorname" [field]', 'press "Speichern" [button]']
    cands = got[1]["cands"]
    assert ["Speichern", "button"] in cands and ["Vorname", "field"] in cands
    assert all(name not in ("Passwort", "Versteckt") for name, _ in cands)
    assert oct(store.dir.stat().st_mode & 0o777) == "0o700"


def test_password_fields_and_excluded_apps_are_never_read(tmp_path):
    rec, store = recorder(tmp_path)
    _, _, pw, _ = window()
    rec.on_event("object:text-changed:insert", pw, now=100)
    _, field, _, save = window(app="Firefox")
    rec.on_event("object:text-changed:insert", field, now=101)
    rec.on_event("object:state-changed:focused", save, now=102)
    assert lines(store) == []


def test_page_loads_and_non_editable_text_are_not_typing(tmp_path):
    rec, store = recorder(tmp_path)
    label = Acc("text", "Status", ("showing",))
    Acc("frame", "W", children=[label])
    rec.on_event("object:text-changed:insert", label, now=100)
    rec.on_event("object:text-changed:insert:system", label, now=101)
    assert lines(store) == []


def test_nothing_while_paused_or_while_freefall_drives(tmp_path):
    rec, store = recorder(tmp_path)
    _, _, _, save = window()
    store.set_paused(True)
    rec.on_event("object:state-changed:focused", save, now=100)
    store.set_paused(False)
    store.agent_marker.write_text("1 0")
    rec.on_event("object:state-changed:focused", save, now=None)
    assert lines(store) == []
    store.agent_marker.unlink()
    rec.on_event("object:state-changed:focused", save, now=None)
    assert len(lines(store)) == 1


def test_one_click_that_focuses_and_checks_is_one_step(tmp_path):
    rec, store = recorder(tmp_path)
    box = Acc("check box", "AGB akzeptieren", ("showing", "focused", "checked"))
    Acc("frame", "W", children=[box])
    rec.on_event("object:state-changed:focused", box, now=100.0)
    rec.on_event("object:state-changed:checked", box, now=100.2)
    assert len(lines(store)) == 1


def test_settings_add_and_remove_excluded_apps(tmp_path):
    p = tmp_path / "own-use.toml"
    p.write_text('exclude = ["Gnome Calculator"]\ninclude = ["Thunderbird"]\n')
    ex = ou.excluded_apps(p)
    assert "gnome-calculator" in ex and "thunderbird" not in ex and "firefox" in ex
