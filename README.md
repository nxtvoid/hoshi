<p align="center">
  <img src="apps/native/icons/icon.png" width="88" height="88" alt="hoshi" />
</p>

<h1 align="center">hoshi</h1>

<p align="center">A desktop home for your coding agents, organized by project.</p>

<p align="center">
  <a href="https://github.com/nxtvoid/hoshi/releases/latest"><strong>Download</strong></a> ·
  <a href="https://github.com/nxtvoid/hoshi/discussions">Discussions</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/readme/hero-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset=".github/readme/hero-light.png" />
    <img src=".github/readme/hero-dark.png" width="100%" alt="hoshi with a finished Claude Code thread on its own worktree, next to the diff of the files it changed" />
  </picture>
</p>

hoshi puts Claude Code, Codex, GitHub Copilot and Google Antigravity to work in one native
app. Threads are organized by project, and each one can work in its own Git worktree, so
agents don't step on each other. hoshi follows each branch from the first message to the
merged pull request.

## Highlights

**Run**

- **The agents you already use.** hoshi drives the CLIs you are signed in to, with your own
  plans. Pick a model per thread, or switch providers in the middle of one.
- **A worktree for each thread, if you want.** Start a thread on a new branch and its
  agent works there, not in your checkout. A setup command per project gets each new
  worktree ready.
- **Agents that work together.** An agent can hand a task to another thread, even on another
  provider, and gets the answer back when it is done.

**Review**

- **See what changed.** Every turn lists the files it touched, with the diff beside the chat.
  Edit an earlier message to go back, and put the files back too when hoshi kept a copy.
- **Pull requests from start to merge.** Commit, push, open, review and merge on GitHub or
  Bitbucket Cloud. An agent can watch its pull request and wake when checks finish, someone
  comments or the branch has merge conflicts.
- **Jira next to the code.** Read an issue beside its thread, and let agents search, update
  and watch issues in Jira Cloud.

**Every day**

- **A browser agents can use.** Agents open your local app in the side panel, click through
  it and read its console, while you watch.
- **Threads that wait their turn.** Snooze a thread until later, and see which ones are
  working, in review or done.
- **Built for long sessions.** A native app written in Rust, not a web page. Long transcripts
  and many running threads stay smooth.
- **Yours to shape.** Light, dark and imported themes, your own fonts, a terminal in every
  thread, in English or Spanish.

## Install

| System                        | Installer | Updates                             |
| ----------------------------- | --------- | ----------------------------------- |
| Windows                       | `.exe`    | Updates itself                      |
| Debian and Ubuntu             | `.deb`    | Updates itself                      |
| macOS on Apple silicon (beta) | `.dmg`    | Tells you when a new version is out |

1. Download the installer from the
   [latest release](https://github.com/nxtvoid/hoshi/releases/latest).
2. Open hoshi and set up at least one agent. hoshi can install Codex and Antigravity and sign
   you in; Claude Code and GitHub Copilot use the CLI on your computer.
3. Add a project folder and start a thread.

> [!NOTE]
> The macOS app is not signed by Apple yet, so macOS refuses to open it the first time. Go to
> System Settings → Privacy & Security and choose Open Anyway.

Going back to an older version? Read [Downgrading](#downgrading) first.

## Contributing

Bug reports and fixes are welcome; features start as an idea in
[Discussions](https://github.com/nxtvoid/hoshi/discussions). See [CONTRIBUTING.md](CONTRIBUTING.md).

## Downgrading

Older versions don't know about some of what newer ones save:

- **Linked worktrees.** Before downgrading, turn off **Delete merged worktrees** under
  **Threads** in Settings to keep them on disk. Older versions ignore explicit links and can
  remove a clean worktree when its checked-out branch has a merged pull request. Upgrading
  again does not restore the folder automatically.
- **Watched pull requests.** A version that only tracks pull requests by branch can send
  alerts for a different pull request or stop watching altogether. After upgrading again,
  check both the linked pull request and its watch status, and restart the watch if needed.

## License

[MIT](LICENSE)
