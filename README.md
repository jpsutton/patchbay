# Patchbay

**One desktop app for chatting and coding with any AI model.**

Patchbay is a desktop app in the style of Claude Desktop. Bring your own provider: OpenAI, Anthropic, OpenRouter, a local model in Ollama or LM Studio, or any endpoint that speaks the OpenAI or Anthropic API. Conversations are saved on your computer, not in someone else's cloud.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/code-tab-dark.png">
  <img alt="Patchbay's Code tab: an agent finds a bug in a Windows installer script, shows its fix as a diff, and confirms the installer still builds" src="docs/images/code-tab-light.png">
</picture>

> **Early days.** Patchbay is young and still has rough edges. [Download the latest release](https://github.com/jpsutton/patchbay/releases/latest), and please report what breaks.

## What it does

### Chat

- Streaming replies with Markdown, code highlighting, math and Mermaid diagrams.
- Attach images, PDFs and text files.
- Edit a message or regenerate a reply, then flip between versions with ‹ ›.
- Custom system prompts per conversation, with a library of saved prompts.
- Chat with a **Grok Bot**: Menu → *New Grok Bot chat…* picks a bot or group, and replies arrive from its thread.
- See the model's reasoning, and dial its thinking effort up or down per message.
- Export any conversation as Markdown or JSON.

### Code

- Point an AI agent at a project folder and let it read, edit and run things, with you in the loop.
- Approve or deny each action inline, or tell it "always allow" for that folder.
- Review every changed file as a diff, and use the built-in terminal.
- Type `/` for the agent's commands and `@` to mention files.
- Add MCP servers in Settings to give the agent more tools, including a Grok Bot preset that lets your agent hand work to a Grok Bot and read the reply.
- Work in two sessions side by side: **Alt+click** a session (**Option-click** on macOS), drag it beside the open one, or pick *Open in split view* from its menu. **Ctrl+]** and **Ctrl+[** move between the panes on every OS, and **Ctrl+Alt+W** (**⌃⌘W** on macOS) closes the focused one.

### Everywhere

- **Ctrl+K** (⌘K on macOS) searches every chat and session and runs commands. **Ctrl+/** lists all shortcuts.
- Pin chats and sessions, filter them by title, and browse them by date.
- A tray icon, notifications when a reply finishes in the background, and an optional global shortcut for quick questions.
- **Settings → Usage** shows what you've spent and how many tokens you've used, per day and per model.

### Across your computers

- Link your computers into a **mesh** (Settings → Mesh). Chats, Code sessions, prompts, providers and MCP servers sync between them live, API keys included, encrypted.
- Drive a Code session running on another computer from this one, or move it over, uncommitted changes and all. If that computer goes offline, take the session over here with its conversation.
- Computers connect directly over a network you already have, such as Tailscale, ZeroTier, a VPN or a Cloudflare Tunnel. No cloud service sits in the middle, and every new computer needs the mesh's passphrase plus your approval.
- **Patchbay Remote**, the Android app, follows and drives your computers' chats and Code sessions from your phone, without holding your API keys. Install it from Patchbay's own F-Droid repository; see [Android](#android).

See [docs/mesh.md](docs/mesh.md) for setup and details.

## Getting started

1. Open **Settings** and add a provider. Presets cover OpenAI, Anthropic, OpenRouter, Ollama and LM Studio.
2. Fetch the provider's model list (or type model names), and pick a default model.
3. Start a chat, or open the **Code** tab and choose a project folder.

API keys are kept in your system's keychain, never in a plain file.

## Installing

Download Patchbay from the [Releases page](https://github.com/jpsutton/patchbay/releases/latest). Packages are available for:

| Platform | Packages |
| --- | --- |
| Linux | `.deb` (Ubuntu 24.04 or newer, Debian 13), `.rpm` (Fedora, openSUSE), AppImage, and Arch Linux packages in the jpsutton pacman repository. Needs glibc 2.39 or newer. 64-bit ARM: `.deb` for Debian 12 or newer and an apt repository. |
| Windows | Installer (`.exe`) and `.msi` |
| macOS | `.dmg` (Apple silicon) |
| Android | Patchbay Remote, the phone app: `.apk` (arm64, Android 8.0 or newer) and an F-Droid repository |

Windows and macOS builds aren't signed by Microsoft or Apple yet, so your system will warn you the first time you open them.

The macOS app, the Windows installers and the AppImage update themselves. When a new release is out, an **Update** button appears above **Settings** in the sidebar. The `.deb`, `.rpm`, Arch and apt packages update through your package manager instead.

### macOS

The easiest way to install or update is the install script. It downloads the latest `.dmg`, checks it against the release's `SHA256SUMS`, and copies Patchbay into `/Applications`:

```sh
curl -fsSL https://raw.githubusercontent.com/jpsutton/patchbay/release/scripts/install-macos.sh | bash
```

Files downloaded with `curl` aren't quarantined, so Patchbay opens without a Gatekeeper prompt. Run the same command again to update.

If you download the `.dmg` in a browser instead, macOS says Apple could not verify that Patchbay is free of malware. After the first attempt to open it, go to **System Settings › Privacy & Security** and click **Open Anyway**. Or clear the quarantine from a terminal:

```sh
xattr -dr com.apple.quarantine /Applications/Patchbay.app
```

For a computer without a display, `patchbayd` runs Patchbay headless and serves the same UI to a browser. It comes in the same formats (`.deb`, `.rpm`, the Arch packages, plus archives for any Linux, Windows and macOS), with systemd units on Linux. See [docs/headless.md](docs/headless.md).

### Debian and Ubuntu on 64-bit ARM (apt)

The Debian 12 build (`arm64`, glibc 2.36 or newer) runs on Debian 12 and 13 and on Ubuntu 24.04. Add the signed apt repository:

```bash
curl -fsSL https://jpsutton.github.io/patchbay/apt/patchbay-archive-keyring.gpg | sudo tee /usr/share/keyrings/patchbay.gpg >/dev/null
```

```bash
echo "deb [signed-by=/usr/share/keyrings/patchbay.gpg] https://jpsutton.github.io/patchbay/apt stable main" | sudo tee /etc/apt/sources.list.d/patchbay.list
```

```bash
sudo apt update && sudo apt install patchbay
```

For a computer without a display, install `patchbayd` instead. The key is the release key, with the fingerprint shown in the Arch Linux section below.

### Arch Linux

Patchbay and `patchbayd` are in the signed [jpsutton pacman repository](https://github.com/jpsutton/arch-repo). Its setup script adds the repository to `/etc/pacman.conf`, trusts its key after checking the fingerprint, and removes the old `[patchbay]` repository, which no longer gets updates:

```bash
curl -fsSLO https://jpsutton.github.io/arch-repo/setup.sh
bash setup.sh --install patchbay
```

To set it up by hand, add this to `/etc/pacman.conf` (and remove an old `[patchbay]` section):

```ini
[jpsutton]
Server = https://jpsutton.github.io/arch-repo/$arch
```

Then trust the repository key and install:

```bash
curl -fsSL https://jpsutton.github.io/arch-repo/jpsutton-signing-key.asc | sudo pacman-key --add -
```

```bash
sudo pacman-key --lsign-key 8476350364502FEDD331B66BEDB90079E3C73E41
```

```bash
sudo pacman -Sy patchbay
```

### Android

Patchbay Remote drives your computers' chats and Code sessions from your phone. It needs at least one computer in a [mesh](docs/mesh.md) to connect through. It runs on Android 8.0 or newer, on 64-bit ARM phones.

The easiest way to install and update it is Patchbay's F-Droid repository, which works in F-Droid, Droid-ify and Neo Store:

1. On the phone, open [jpsutton.github.io/patchbay/fdroid](https://jpsutton.github.io/patchbay/fdroid/) and tap **Add to F-Droid**.
2. Install **Patchbay Remote** from that repository. New releases then show up as regular app updates.

To add the repository by hand, use the address `https://jpsutton.github.io/patchbay/fdroid/repo` and check that its fingerprint is:

```
D634BFC58A496FCEA75C541E594E68578D9070BEF965C92752F2EBEA1EA25E8F
```

You can also download `patchbay-remote-<version>-arm64.apk` from the [Releases page](https://github.com/jpsutton/patchbay/releases/latest) and install it directly, or let [Obtainium](https://obtainium.imranr.dev) follow the releases. Android asks you to allow installs from your browser or Obtainium the first time.

To join the phone to your mesh, see [From your phone](docs/mesh.md#from-your-phone).

### Checking a download

Every release file comes with a signature, and the release includes a signed `SHA256SUMS`. The release key is [`packaging/patchbay-signing-key.asc`](packaging/patchbay-signing-key.asc), fingerprint `0D3A 064D DF8B 635F D858  94E9 B3A7 618B 4B88 E5D7`.

```bash
gpg --import patchbay-signing-key.asc
```

```bash
gpg --verify SHA256SUMS.sig SHA256SUMS && sha256sum --check --ignore-missing SHA256SUMS
```

## Building from source

You need Rust, Node.js 20 or newer with pnpm. On Linux you also need the [Tauri system packages](https://v2.tauri.app/start/prerequisites/), including WebKitGTK 4.1.

```bash
git clone https://github.com/jpsutton/patchbay.git
```

```bash
cd patchbay && pnpm install && pnpm tauri build
```

The finished app and installers land in `src-tauri/target/release/bundle/`.

To work on Patchbay itself, see [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## How it works

Patchbay has its own coding agent, built into the app. It runs on the providers and models you set up, and talks to them directly in whichever API they speak: OpenAI Chat Completions (which also covers Ollama, LM Studio, OpenRouter and most other hosts), OpenAI Responses, Anthropic Messages and Google Gemini. It reads, searches and edits files, runs commands, fetches web pages, calls your MCP servers, plans before it changes anything, runs subagents, summarizes long conversations to keep going, and can rewind a session together with the files it changed. How it works is in [docs/design/harness.md](docs/design/harness.md).

Patchbay talks to coding agents over the [Agent Client Protocol](https://agentclientprotocol.com), an open standard. So a Code session can also run an agent you already have installed and signed in to:

- [Grok Build](https://github.com/xai-org/grok-build), when `grok` is on your `PATH` (or its path is set in Settings). It runs on your Patchbay providers.
- [Claude Code](https://claude.com/claude-code), through the [Claude Agent ACP adapter](https://github.com/agentclientprotocol/claude-agent-acp). Patchbay runs the adapter with `npx` when it isn't installed.
- [OpenCode](https://opencode.ai)
- [Cursor CLI](https://cursor.com/cli)
- [Kilo Code](https://kilo.ai) CLI

These agents use their own sign-in and model list. Pick the default agent in Settings → Coding agents.

### Grok Build Cloud

[Connect Grok Build Cloud](docs/grok-build-cloud.md) in Settings → Coding agents to run a Code session on a managed VM, a named machine or a worker pool. Patchbay's built-in agent can also delegate a task with your approval. Grok runs the agent and may bill your account.

## Known limitations

- Only Anthropic and Gemini models read PDFs directly. Other models get the PDF's text, or page images when a page has no text.
- Chat can't use tools yet, so MCP servers only work in the Code tab.
- On Wayland, the global shortcut may not work. The tray icon on Linux needs a desktop that supports tray icons (StatusNotifier).
- No auto-update yet, and no support for Office files (Word, Excel, PowerPoint).

## License

Patchbay is licensed under the [Apache License 2.0](LICENSE). It includes open-source components; see [NOTICE](NOTICE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
