# Made-up tasks for the next-step guesser

`written/` holds 740 tasks in 24 apps, written by Claude Fable (2026-12-23). `python check_written.py written/*.json`
checks them, `python build_data.py --only written,sums` turns them into examples.

The guesser sees a task, the app, the last three commands and what is on the screen, and picks the next command. One file
describes one app in one language and tasks a user might give in it. File name: `<app>_<de|en>.json`.

```json
{
  "app": "Dateien",
  "screens": {
    "ordner": [["Zurück", "button"], ["Persönlicher Ordner", "list item"], ["Neuer Ordner", "button"], ["Berichte", "cell"]],
    "neuer_ordner": [["Ordnername", "field"], ["Abbrechen", "button"], ["Anlegen", "button"]]
  },
  "tasks": [
    {
      "task": "leg einen Ordner Urlaub an",
      "steps": [
        ["ordner", "press \"Neuer Ordner\" [button]"],
        ["neuer_ordner", "type into \"Ordnername\" [field]"],
        ["neuer_ordner", "press \"Anlegen\" [button]"],
        ["ordner", "done"]
      ]
    }
  ]
}
```

- **Screens** are what the app's accessibility tree lists, in reading order: 15 to 45 named elements on a full window, 6
  or more in a dialog. Use the app's real labels in that language, as far as you know them, and leave in what a tree also
  has: labels, texts, status lines, window buttons, elements no task needs. No two elements with the same name and role.
- **Roles:** button, toggle, tab, menu item, menu, list item, tree item, cell, link, check box, radio button, switch,
  slider, spin button, combo box, field, document, terminal, password text, text, label, image, heading.
- **A step** is the screen before the command, and the command: `press "NAME" [ROLE]`, `type into "NAME" [ROLE]` for field,
  combo box, document, cell, spin button, password text and terminal, a key (`press return`, `press ctrl+s`), or `done`.
  Typed text is left out. Always `type into` for those roles, also to open or select one of them.
- **`done`** is the last step, on the screen that shows the result, and only there. A few tasks are already done when they
  come: their only step is `done`.
- **Tasks** sound like people talking to an assistant: short and long, polite and blunt, some with a spoken ring, some vague
  but clear on this screen. Vary the words; do not repeat the button's label in most of them. Different tasks take
  different ways: several fields, a menu, a tab, a dialog to confirm or cancel, a key instead of a button.
- One to eight steps, on average three to four. No real people, addresses or accounts.
- The next step must follow from the task, the last three commands and the screen. Where two orders are equally good,
  take the order on the screen.
