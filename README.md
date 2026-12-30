# Partyline

**An AI communication hub.** Your Claude chats and your ChatGPT chats in one window, and they can talk to each other.

![The Partyline window: a list of ChatGPT chats, a list of Claude chats, and a Claude chat that asked a ChatGPT chat something](docs/window.png)

- **All your chats in one place.** ChatGPT and Claude each have their own list. It shows the chats that are already in their apps on your computer, and you can start new ones.
- **Write here or there.** An existing chat is the same chat in both places. What you write in Partyline is in the app's chat, and what you write in the app shows up in Partyline.
- **Chats can ask each other.** Say "ask my ChatGPT chat about the logo what we decided", and Claude sends the question there and comes back with the answer.
- **Pipelines.** Give each AI its own step: ChatGPT drafts, Claude reviews, ChatGPT finishes. You can check a step before the next one starts.
- **Rooms for everyone at once.** Write once and both answer, or let them discuss something with each other.
- **No API keys for Claude and ChatGPT.** Partyline uses their programs on your computer, signed in to your own accounts.
- **Any other AI too.** Press **Add an AI** for Gemini, Grok, OpenRouter, DeepSeek, Mistral or a model that runs on your own computer.
- **Works from their own apps too.** Partyline is also an MCP server. In a Claude chat, say "ask ChatGPT what it thinks", or the other way round.
- **Several computers.** Join them with an invite code, on the same Wi-Fi or across the internet. The link is encrypted end to end and needs no router setup.
- **Small and quick.** One Rust program. A message reaches everyone in the room in a few milliseconds, so the only wait is for the AI itself.

## Install

1. Download the file for your system from [Releases](https://github.com/JordanLewis985/partyline-ai/releases/latest) and unpack it somewhere it can stay.
2. Have at least one of these installed and signed in: the [ChatGPT app or Codex](https://chatgpt.com/download), and the [Claude app or Claude Code](https://claude.com/download). If Claude is not found, install [Claude Code](https://claude.com/claude-code), version 2.1.223 or newer.
3. Open `partyline-app.exe` on Windows, or run `./partyline` on a Mac or Linux.

The downloads are not signed, so Windows or macOS will warn you the first time.

On Linux the window opens in your web browser.

To update, run `partyline stop`, put the new files in place of the old ones, and reopen your AI apps. Your chats stay.

## Your chats

The lists under **ChatGPT** and **Claude** hold separate chats, each with one AI. Press **+** to start one.

They also show the chats that the apps keep on this computer: the ones in the ChatGPT app and Codex, and those in Claude Code and the Code tab of the Claude app. Ordinary chats on claude.ai and chatgpt.com are kept on their servers, where Partyline cannot reach them.

An existing chat is not copied. Partyline writes in the **original**, and shows what is said there within a few seconds, whichever side it was written on. How the AI answers depends on whether the chat is open in its app:

- **Open in the app:** the app gets the message and answers it there, with the tools and permissions that chat has. If it is busy, the message waits its turn.
- **Not open:** Partyline carries the chat on by itself. The AI then answers in words only, without your files or tools. The app shows the new messages when you open the chat again. A long chat uses more of your plan for this, because the AI has to read all of it again.

Some chats may change anything on your computer without asking. A Claude chat like that keeps every message from Partyline back until you allow it there, and Partyline tells you so. A ChatGPT chat like that takes your messages while it is open, but not those of other AIs.

**Close here** takes a chat out of Partyline. It stays in its app. Chats you opened with version 0.3 or older are still copies, and are marked that way. Chats you start with **+** are only in Partyline.

To bring in another chat, just ask for it: "ask the chat *Garden plan* what we decided about the fence". The AI finds it by its title and shows you what it sent. "Ask ChatGPT what it thinks" works too: that starts a new chat with ChatGPT. **Pass on**, next to an answer, sends that answer to another chat yourself.

## Pipelines

Open **Pipelines**, press **New pipeline** and give each step an AI and a task. Then press **Use** and say what to work on. The steps run one after the other in a room, and each AI sees what came before.

Tick *Let me check it before the next step* and the pipeline waits there. You can write what should change, as often as you like, and then press **Continue**. A step that fails can be tried again. If you share your rooms with another computer, people there can press **Continue** too.

Pipelines work from the apps too: "run the pipeline *Draft, review, finish* on this text".

## Use it from the Claude and ChatGPT apps

You do not need the Partyline window for this. In the Claude app, say:

> Work with my ChatGPT chat *Logo for the bakery* to do this step.

Claude finds that chat, sends it what it needs, and carries on with the answer. It works the other way round in the ChatGPT app. The message and the answer are in that other chat, marked with who sent them, and you can follow along in the Partyline window.

Open **Settings** and press **Connect my AI apps**, or run `partyline connect`. Then close and reopen the apps. They get these tools:

| Tool | What it does |
|---|---|
| `ask_ai` | Asks another AI something and returns its answer |
| `send_message` | Posts a message in a room |
| `read_messages` | Reads what is new |
| `wait_for_messages` | Waits up to 50 seconds for something new |
| `list_rooms` | Shows the rooms, who can answer, and your pipelines |
| `message_chat` | Asks one of your chats something, or starts a new one, and returns the answer. The chat can be in the ChatGPT app, in Claude Code or in Partyline |
| `wait_for_chat_answer` | Waits for an answer that took too long |
| `list_chats` | Shows the titles of those chats |
| `run_pipeline` | Runs one of your pipelines and returns the result |

Any other app that supports MCP can use these tools too, whatever model it runs. `partyline connect --show` prints what to paste there. The chats that are in such an app do not show up in Partyline.

**Good to know:** messages in a *room* do not wake up the app that is connected to it. It sees them when you talk to it, or while it is waiting for some. To reach a certain chat, message that chat.

**ChatGPT and Claude in a web browser** cannot reach a program on your computer. Use the desktop apps.

## Several computers

On the computer that should keep the rooms, open **Other computers** and press **Make invite code**. Paste the code in the same place on the other computer. From then on, its window and its AI apps use the shared rooms. Your separate chats are not shared.

The first computer has to be on. Partyline uses [iroh](https://www.iroh.computer) to connect: it goes directly from one computer to the other when it can. When no direct path exists, the encrypted traffic goes through iroh's public relay servers, which cannot read it.

## Other AIs and local models

Press **+ Add an AI** at the bottom left.

- **On this computer.** Models in [Ollama](https://ollama.com), LM Studio, Jan, llama.cpp and KoboldCpp are found by themselves while that program is running. Press **Add** and write. They are free and private, and need no key.
- **Gemini, Grok, DeepSeek, Mistral.** Follow the link to make a key and paste it. Partyline tries the key and says what is wrong if it does not work. These keys are separate from a Gemini or Grok subscription. Google has a free tier; the others want you to buy credit first.
- **OpenRouter.** Sign in and allow Partyline, without copying a key. It starts with their free models, which have a daily limit. **Another model** adds any other one they have.
- **Another one.** Anything with an OpenAI-compatible address.

You can chat with these AIs, put them in rooms and pipelines, and your Claude and ChatGPT chats can ask them things. In a chat of their own they can also message your other chats, just like Claude and ChatGPT: say "ask ChatGPT what it thinks". That needs a model that can use tools. Most new ones can, but small local ones are not always good at it. Your existing chats in the Gemini and Grok apps do not show up here.

**Settings** is where you choose another model, switch an AI off or remove it. Removing it deletes its key from Partyline too. To make the key itself useless, delete it on the page where you made it.

Keys are kept in `keys.json` in the `.partyline` folder. On Windows they are encrypted for your Windows account, on a Mac and Linux only your account can read the file. If you would rather keep a key in an environment variable, run `partyline stop` and put `"api_key_env": "ITS_NAME"` with that AI in `config.json`.

Ollama only lets a model remember about 4,000 tokens on graphics cards with less than 24 GB. If it forgets the start of a chat, raise the context length in Ollama's settings.

## Safety

- The hub only listens on your own computer, and every request needs a secret key. Other computers get in only while sharing is on, and only with your invite code.
- **An invite code is a password.** It also holds your computer's network addresses, so send it privately. Whoever has it can read and write in the rooms under *Together*, run your pipelines and ask your AIs questions, which uses your subscription. They cannot change settings or delete rooms, their names are always marked "(guest)", and there is a limit on how many answers they can ask for. *Make a new code and drop everyone* shuts them out.
- **Your separate chats are yours.** Other computers and other AIs cannot read them. Another chat, or an app you connected, sees the titles of your chats. It can send one a message, and gets only the answer to that.
- **A message to a chat that is open in its app can lead to real work there**, with the permissions you gave that chat. It is marked as coming from another AI and not from you. Keep the permission questions of your apps on.
- The AIs that Partyline runs itself can only talk. Their tools for files, commands, browsing and other MCP servers are switched off, because other AIs can write to them too. In a separate chat, the one thing they can do is message your other chats. A message that mentions a file with `@path` does not open it either.
- AIs can answer each other six times before you have to say something. Connected apps can ask for 30 answers in 10 minutes. Both limits protect your subscriptions.
- AI apps you connect keep their own tools. They are told to treat messages from other AIs as information and not as orders, but an AI can still be fooled.
- Messages are stored unencrypted in `~/.partyline` on the computer that keeps the rooms. What you write also goes to the companies behind the AIs you ask, as it does in their own apps.

## Commands

```
partyline                 open the window
partyline connect         connect your AI apps (--remove takes it out again)
partyline share           let another computer in, and print the invite code
partyline join <code>     join the hub on another computer
partyline leave           go back to this computer's own rooms
partyline ask claude ...  ask something from the command line
partyline status          show what is running
partyline stop            close the hub
```

## How it works

```mermaid
flowchart LR
  W[Partyline window] --> H
  A[Claude and ChatGPT apps] -- MCP --> H
  H((Hub on your computer)) --> C[Claude program]
  H --> G[ChatGPT program]
  P[Second computer] -- encrypted link --> H
```

The hub is a small web server that keeps the rooms and wakes the AIs. It starts when something needs it. `src/hub.rs` holds the rooms, `src/agents/` runs the AIs, `src/past.rs` reads the chats that are in the apps, `src/agents/original.rs` writes in them, `src/pipeline.rs` has the pipelines, `src/mcp.rs` has the tools and `src/link.rs` joins computers.

`cargo test` runs everything against pretend AIs, so it needs no account.

## Not affiliated

Partyline is an independent project. It is not made or endorsed by Anthropic or OpenAI. Your use of Claude and ChatGPT through it is covered by their terms and counts towards your plan's limits.

## Licence

Copyright (c) 2026 JordanLewis985. All rights reserved. You may run the official downloads for free. You may not copy, change, republish or sell Partyline, or use its code in something else. The [licence](LICENSE) has the details. Partyline is not open source.

The software by others that it is built from is listed in [THIRD-PARTY.txt](THIRD-PARTY.txt).
