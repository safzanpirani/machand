# machand

A small Mac daemon that lets an agent read and use app windows without taking over the screen.
The person's front app and mouse pointer stay where they are.

It speaks the [winhand](https://github.com/safzanpirani/winhand) protocol, so one client drives
both a Mac and a Windows PC.

## What it does

- Reads a window as a list of controls, or as a JPEG. A typical window takes 40 to 100 ms.
- Presses, types, sets values, chooses from lists, moves sliders, scrolls and sends shortcuts to
  windows in the background, and reads the result back before it reports success.
- Types into Finder's name box and into apps that listen for keys themselves, such as Calculator.
- Gives the front back when an app it uses comes forward by itself: at most twice per request, and
  not when the person has just clicked or pressed a modifier key, as in Command-Tab.
- Runs menu bar commands without opening the menus, also in an app that has no window open.
- Waits for a change with accessibility events.
- Says of every text field what it is, in `class_name`: `AXSecureTextField` for passwords, and also for the
  field with the keyboard while the system's secure input is on. A field without it could not be judged.

## Install

```sh
cargo build --release
sh scripts/install.sh target/release/machand
~/.local/bin/machand permissions --request
```

Turn on MacHand under System Settings > Privacy & Security, in both Accessibility and Screen &
System Audio Recording. `install.sh` signs every build with one certificate that it makes on the
Mac, so updates keep the permissions.

## Use

```sh
machand call --op '{"method":"windows"}'
machand call --op '{"method":"observe","window":{"process":"TextEdit"}}'
machand call --op '{"method":"menu","window":{"process":"TextEdit"},"path":["File","New"]}'
```

`machand call --op -` reads the request from stdin. `--out-body FILE` saves a capture.

## Limits

- Some system prompts (Touch ID, passwords, consent) accept only a real click.
- Open and save panels run in a process of their own. Their fields and buttons work; keys such as
  Escape do not reach them.
- A switch the person makes with plain keys only, such as Return in a launcher, can be undone if it
  goes to an app in use at that moment.
- Menu bar items that macOS hides behind its overflow button are not readable.
- Only windows can be captured, not the whole screen.
- A locked Mac stays locked: a person has to unlock it. If the display is only asleep, machand wakes it.

## Credits

How window-server events reach background windows was learned from
[Cua Driver](https://github.com/trycua/cua) (MIT) and
[agent-desktop](https://github.com/vercel-labs/agent-desktop) (Apache-2.0).

## License

MIT or Apache-2.0, at your option. See `THIRD-PARTY-NOTICES.txt` for code based on other projects.
