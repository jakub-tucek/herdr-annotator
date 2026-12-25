# Herdr Annotator

Code review inside **[Herdr App](https://herdr.dev)**. Comment on a diff and send
the review to the agent working in that checkout. Works with local and SSH worktrees.

![Full review with split diff and inline feedback](preview.png)

## Features

- **Diffs:** uncommitted work, any commit, or a whole branch, unified or split.
- **Comments:** on lines, ranges, or files. They survive restarts and follow moved code.
- **Delivery:** send all comments to the source chat as one message, or ask a quick question.
- **GitHub:** read PR threads, pass them to the agent, and reply.
- **File order:** optionally let OpenCode or Pi sort changed files for reading.

## Install

Requires macOS or Linux, Herdr App, herdr-core (`hc`), Git, Rust, and Python 3.
GitHub threads also need a signed-in [`gh`](https://cli.github.com). Remote machines
need no extra install.

```sh
git clone https://github.com/jakub-tucek/herdr-annotator.git
cd herdr-annotator
python3 scripts/install.py
```

To open it from Herdr's **Changes** button, install into a personal layout:

```sh
herdr-app do layout.clone '{"name":"main","as":"my-review"}'
python3 scripts/install.py --layout my-review
```

## Use

1. Click **Changes** for the sidebar, or **↗** for a full review tab.
2. Choose **Uncommitted**, **Commit**, or **Branch**.
3. Click a line, or Shift-click for a range. Write a comment and save it.
4. Click **Review & send…**, add an optional note, then **Send review**.

| Action | How |
| --- | --- |
| Save comment, then open and confirm send | ⌘Enter / Ctrl+Enter, one press per step |
| Find in diff (full review) | ⌘F / Ctrl+F |
| Copy selected code | ⌘C / Ctrl+C |
| Ask about a line or hunk | Right-click it |
| Copy a file's path, open it in VS Code, or revert it to HEAD | Right-click the file |

## Good to know

- Comments stay on your machine. Reviewing never modifies the repository;
  only **Revert to HEAD** and its **Undo** do.
- Nothing is sent or posted without a click or shortcut. GitHub replies post from your `gh` account.
- **Order logically** sends file paths and diff samples to your AI model.
- Annotator checks for a new release daily and installs it only when you click **Update**.

## More

- [User guide](docs/guide.md): all features, [shortcuts and API](docs/guide.md#commands-and-open-file-api), [limits](docs/guide.md#limits)
- [Mod recipe](RECIPE.md): how it is built
- [Development](docs/guide.md#development) and [releases](docs/releases.md)

[MIT license](LICENSE)
