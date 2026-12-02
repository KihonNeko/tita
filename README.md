# tita

Learn Morse code by ear, in your terminal.

tita plays a character, you type what you heard. Characters are sent at full
speed with long pauses between them, so you learn the *sound* of each letter
instead of counting dots and dashes. New characters unlock once you reach 90 %
accuracy on the current ones.

The interface is available in English and French. It starts in your system
language; change it in **Settings → Interface language** (**Réglages → Langue de
l'interface**).

## Install

Download the archive for your system from the
[releases page](https://github.com/KihonNeko/tita/releases), extract it and run
`tita` from a terminal.

| System  | Sound                                                        |
|---------|--------------------------------------------------------------|
| Linux   | needs `pw-cat` (PipeWire) or `aplay` (alsa-utils) installed  |
| macOS   | works out of the box                                         |
| Windows | works out of the box                                         |

On macOS the binary is not signed: the first time, allow it with
`xattr -d com.apple.quarantine tita`.

Or build from source with [Rust](https://rustup.rs):

```
cargo install --git https://github.com/KihonNeko/tita
```

### Android

The same interface runs on Android (8.0 or later), drawn as a character grid
and driven by touch: tappable lists, an on-screen keyboard that grows with the
characters you unlock, and keying pads for the sending mode. A Vail adapter
plugged into the phone works as a straight key (it stays in keyboard mode:
MIDI is not used on Android).

Download `tita-…-android.apk` from the
[releases page](https://github.com/KihonNeko/tita/releases) and open it on your
phone; Android asks once for permission to install apps from that source.
Wired headphones or the phone speaker work best: Bluetooth adds a delay that
skews reaction times and makes the sending mode hard to use.

To build it yourself, with the Android SDK and NDK installed:

```
rustup target add aarch64-linux-android armv7-linux-androideabi
ANDROID_HOME=/path/to/sdk mobile/build-apk.sh    # -> target/apk/tita.apk
```

To try the phone layout on a computer,
`cargo run -p tita-mobile --example preview` opens a phone-sized window where
the mouse stands in for a finger.

## Update

Once a day at startup, tita asks GitHub whether a newer version exists. When
there is one, the menu says so: press `u` to download and install it, then
start tita again. Nothing is installed without you asking.

```
tita update               # same thing from the command line
```

The check can be turned off in **Settings → Check for updates**. It needs
`curl` and `tar`, which Windows 10 and later, macOS and most Linux systems
already have. If tita sits in a folder you cannot write to, update it the way
you installed it.

On Android the menu shows the same notice: tap it, and your browser downloads
the new APK. Open the downloaded file and Android updates the app in place,
keeping your settings and progress. This works between published releases,
which are all signed with the same key; a build taken from the
`android-preview` pre-release may be signed differently and has to be
uninstalled first.

## Use

```
tita                      # start the trainer
tita play "CQ CQ" --wpm 20   # play some text in Morse
tita show "SOS"           # print the dot/dash patterns
```

In the menu: `↑` `↓` to choose, `Enter` to start, `Esc` to stop a session or
go back, `q` to quit.

Start with **Letters**. You begin with E and T; the rest follows as you
progress. Short sessions, several times a day, work best.

## Modes

| Mode            | In French        | What it does                                                                 |
|-----------------|------------------|------------------------------------------------------------------------------|
| Letters         | Lettres          | One character plays, you press its key. Mistakes are replayed and come back. |
| Endless letters | Lettres sans fin | Same, with no time limit and no pause: trains reaction time.                 |
| Discover        | Découverte       | Listen to the unlocked characters with their pattern shown.                  |
| Koch            | Koch             | Groups of 5 characters at full speed; you copy, it is graded at the end.     |
| Stream          | Flux             | A continuous stream that never waits for you; speed adapts to your accuracy. |
| Words           | Mots             | Common words (French or English) made only of the letters you know.          |
| Head copy       | Copie de tête    | The whole word plays first, then you type it from memory.                    |
| Radio           | Radio            | Callsigns, Q codes and abbreviations, simulated contacts.                    |
| Sending         | Émission         | Send Morse with a key on a Vail adapter, or the keyboard; tita decodes it.   |
| Statistics      | Statistiques     | Accuracy and reaction time per character, most frequent confusions.          |
| Settings        | Réglages         | Language, speeds, tone, volume, session length, learning order.              |

## Sending

Pick **Sending**, choose your settings, press `Enter`:

- **Exercise**: single characters, words made of the letters you know, or free
  sending where everything you key is decoded.
- **Number of exercises**: 10, 20, 30 or 50, then the summary. With a key or
  an adapter the summary also grades your rhythm (length of dots and dashes,
  spacing inside a character) and gives your real sending speed.
- **Target speed**: 5 to 35 wpm, separate from the listening speeds.
- **Decoder tolerance**: how long a silence ends a character.

During an exercise `Tab` plays the target, `Enter` skips it, `Esc` ends the
session.

### With a Vail adapter

Plug a [Vail adapter](https://vailadapter.com) (any version, including the
Vail Lite USB stick) and open **Sending**: tita finds it over USB MIDI, shows
its name at the top of the screen, and sets it up for you.

- **Keyer (adapter)**: what the adapter does with your key. *Straight key* for
  a straight key, *Iambic A/B* for a dual paddle, and so on. The Vail Lite has
  no buttons, so this is where you set it.
- **Sidetone (adapter)**: the computer, or the adapter's own buzzer. The buzzer
  has no delay; use it if you have one.

The keyer type and the speed are stored in the adapter itself, so other
software will find it as tita left it. On leaving the screen the adapter goes
back to keyboard mode, as when you plug it in.

On Linux tita talks to the adapter through `/dev/snd/midi*`; close other
programs using it (a browser tab with Vail, for instance). If MIDI is not
available, the adapter still works in its keyboard mode in terminals that
support the kitty keyboard protocol (kitty, foot, Ghostty, recent Alacritty).

### With the keyboard

`.` or `j` sends a dot, `-` or `k` a dash. In the terminals listed above,
`Space` or `Ctrl` held down works as a straight key.

## Characters

62 characters: letters, digits, punctuation, É À È Ç, and special signals.
Special signals are typed with one key each:

| Key | Signal | Meaning                |
|-----|--------|------------------------|
| `+` | AR     | end of message         |
| `=` | BT     | break                  |
| `(` | KN     | over to you only       |
| `&` | AS     | wait                   |
| `<` | KA     | start of transmission  |
| `>` | SK     | end of contact         |
| `#` | HH     | error (8 dots)         |
| `*` | SOS    | distress               |

Two learning orders are available in **Settings**: lessons by groups of letters
(E T, then I M S O, ...) or the classic Koch order (K M U R E S ...).

## Settings

- **Interface language**: English or French.
- **Check for updates**: look for a newer version at startup (default: yes).
- **Character speed**: how fast each character is sent (default 20 wpm).
- **Effective speed**: overall speed, set by the pauses (default 8 wpm).
  Raise it as you improve.
- **Word list language**: French or English words in the word modes.
- If you already know some letters, unlock them by hand at the bottom of the
  list.

Settings and progress are stored in your user config and data folders
(`~/.config/tita` and `~/.local/share/tita` on Linux). On Android they
live in the app's private storage and go away if you uninstall it.
