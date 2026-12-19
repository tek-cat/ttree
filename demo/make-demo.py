#!/usr/bin/env python3
"""Write demo.tape and captions.json from one list of steps.

Each step is a caption and the keys pressed under it. Generating both from
the same list keeps the captions in time with the recording: the timings are
summed here exactly as VHS spends them (every key costs one TypingSpeed, every
Sleep its own length), so a step's caption starts with its first key.

Run by record-demo.sh; not meant to be run on its own.
"""
import json
import sys

TYPING = 0.09  # seconds per key, VHS's TypingSpeed
# Every pause in STEPS is stretched by this, so the pace can change without
# touching each step. Typing keeps its own speed.
PACE = 1.65

# (key shown in the caption, caption, actions). An action is ("type", text),
# ("key", vhs key name) or ("sleep", seconds).
# Normal mode is named first and every command shown in it; interactive mode
# comes after, so nothing is typed into a pane before the two are told apart.
STEPS = [
    ("", "ttree tiles the windows of a tmux session", [("sleep", 1.8)]),
    ("", "ttree starts in normal mode, where keys run commands", [("sleep", 2.2)]),
    ("i", "import running windows from another tmux session", [
        ("key", "i"), ("sleep", 0.5), ("type", "agent"), ("sleep", 0.3), ("key", "Enter"), ("sleep", 1.2),
        ("key", "i"), ("sleep", 0.2), ("type", "tests"), ("key", "Enter"), ("sleep", 0.6),
        ("key", "i"), ("sleep", 0.2), ("type", "git"), ("key", "Enter"), ("sleep", 1.4),
        # Onto the tests, so the tab and the stack open on a pane with
        # something in it rather than an empty prompt.
        ("key", "h"), ("sleep", 0.6),
    ]),
    ("w", "turn the row of panes into tabs", [("key", "w"), ("sleep", 2.4)]),
    ("s", "turn the tabs into a stack, with titles in a list", [("key", "s"), ("sleep", 2.4)]),
    ("H", "move the editor out to sit beside the stack", [
        ("key", "k"), ("key", "k"), ("key", "k"), ("key", "k"), ("sleep", 0.8),
        ("key", "H"), ("sleep", 2.6),
    ]),
    ("h j k l", "move focus; the stack opens the pane you pick", [
        ("key", "l"), ("sleep", 1.0), ("key", "j"), ("sleep", 1.0), ("key", "j"), ("sleep", 1.4),
    ]),
    ("a  ,", "select the whole stack and name it", [
        ("key", "a"), ("sleep", 1.0), ("type", ","), ("sleep", 0.4), ("type", "agents"), ("sleep", 0.3),
        ("key", "Enter"), ("sleep", 1.8),
    ]),
    ('"', "open a new shell below the editor", [
        ("key", "d"), ("sleep", 0.4), ("key", "h"), ("sleep", 0.6), ("type", '"'), ("sleep", 2.2),
    ]),
    ("x", "close the new shell; ttree asks first", [
        ("key", "x"), ("sleep", 1.4), ("key", "y"), ("sleep", 1.2), ("key", "l"), ("sleep", 0.8),
    ]),
    ("Enter", "interactive mode: type into the pane", [
        ("key", "Enter"), ("sleep", 1.6),
        ("type", "git log --oneline --no-decorate -8"), ("sleep", 0.4), ("key", "Enter"), ("sleep", 1.8),
    ]),
    ("Ctrl+B d", "your tmux prefix, then d: back to normal mode", [
        ("key", "Ctrl+B"), ("key", "d"), ("sleep", 2.0),
    ]),
    ("q", "quit ttree; the panes keep running in tmux", [
        ("key", "q"), ("sleep", 0.8), ("type", "tmux ls"), ("key", "Enter"), ("sleep", 1.6),
    ]),
    ("", "start ttree again and the layout comes back", [
        ("type", "ttree --no-animations"), ("sleep", 0.3), ("key", "Enter"), ("sleep", 3.4),
    ]),
]

# The poster: the end of this step (by its caption), a moment before the next.
POSTER_AFTER = "interactive mode: type into the pane"


def vhs_string(text):
    """A VHS string literal: backticks when the text holds a double quote."""
    if '"' not in text:
        return f'"{text}"'
    if "`" not in text:
        return f"`{text}`"
    raise ValueError(text)


def main(tape_path, captions_path):
    lines = [
        "Output demo-raw.mp4",
        "Set Shell bash",
        "Set FontFamily \"JetBrains Mono\"",
        "Set FontSize 21",
        "Set Width 1440",
        "Set Height 860",
        "Set Padding 18",
        "Set Framerate 30",
        f"Set TypingSpeed {int(TYPING * 1000)}ms",
        'Set Theme { "name": "rose-pine", "black": "#26233a", "red": "#eb6f92", '
        '"green": "#31748f", "yellow": "#f6c177", "blue": "#9ccfd8", "magenta": "#c4a7e7", '
        '"cyan": "#ebbcba", "white": "#e0def4", "brightBlack": "#6e6a86", "brightRed": "#eb6f92", '
        '"brightGreen": "#31748f", "brightYellow": "#f6c177", "brightBlue": "#9ccfd8", '
        '"brightMagenta": "#c4a7e7", "brightCyan": "#ebbcba", "brightWhite": "#e0def4", '
        '"background": "#191724", "foreground": "#e0def4", "selection": "#403d52", '
        '"cursor": "#e0def4" }',
        "",
        "Hide",
        'Type "clear && ttree --no-animations"',
        "Enter",
        "Sleep 3.5s",
        "Show",
        "",
    ]
    captions = []
    t = 0.0
    for key, text, actions in STEPS:
        start = t
        lines.append(f"# {text}")
        for kind, value in actions:
            if kind == "sleep":
                value = round(value * PACE, 2)
                lines.append(f"Sleep {value}s")
                t += value
            elif kind == "type":
                lines.append(f"Type {vhs_string(value)}")
                t += TYPING * len(value)
            elif kind == "key":
                # A single printable key is typed; named keys are VHS commands.
                lines.append(f"Type {vhs_string(value)}" if len(value) == 1 else value)
                t += TYPING
        lines.append("")
        captions.append({"start": round(start, 2), "end": round(t, 2), "key": key, "text": text})
    lines.append("Hide")
    with open(tape_path, "w") as f:
        f.write("\n".join(lines) + "\n")
    with open(captions_path, "w") as f:
        json.dump(captions, f, indent=1)
    out_dir = captions_path.rsplit("/", 1)[0]
    write_filter(captions, out_dir)
    # The length the captions were timed against. VHS runs about 1% quicker
    # than its own Sleeps and TypingSpeed add up to, which put the late
    # captions a third of a second behind their keys; demo-setup.sh
    # stretches the recording to this length before captioning it.
    with open(f"{out_dir}/length.txt", "w") as f:
        f.write(f"{t:.3f}\n")
    print(f"{len(STEPS)} steps, {t:.1f}s")


BAND = 108  # caption band under the terminal, in pixels
SIZE = 40  # caption font size: about 10 px with the video phone-sized
CHIP = 58  # height of the key's chip
FONT = "/usr/share/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf"
BOLD = "/usr/share/fonts/jetbrains-mono/JetBrainsMono-Bold.ttf"


def write_filter(captions, out_dir):
    """An ffmpeg filter script: a band under the video, and in it each
    step's key (in a lavender chip) and caption, shown for its step.

    The chip is a drawn box of a fixed height (placed with `ih`, the frame's
    height: inside drawbox, `h` is the box's own), not drawtext's own box, which
    hugs each glyph's ink and so made `"` tiny and `Enter` tall. Text goes
    through textfile= so no caption needs ffmpeg's escaping, and both texts
    are placed by the font's line box (y_align=font), so a key and its
    caption share a baseline. JetBrains Mono is monospaced, so widths are
    0.6 em per character.
    """
    parts = [f"pad=iw:ih+{BAND}:0:0:color=0x191724"]
    text_y = f"h-{BAND}+({BAND}-{round(SIZE * 1.32)})/2"
    for i, c in enumerate(captions):
        on = f"enable='between(t,{c['start']},{c['end'] + 0.05})'"
        x = 36
        if c["key"]:
            width = round(len(c["key"]) * SIZE * 0.6) + 28
            parts.append(
                f"drawbox=x={x}:y=ih-{BAND}+({BAND}-{CHIP})/2:w={width}:h={CHIP}:"
                f"color=0xc4a7e7:t=fill:{on}"
            )
            kf = f"{out_dir}/key{i}.txt"
            with open(kf, "w") as f:
                f.write(c["key"])
            parts.append(
                f"drawtext=fontfile={BOLD}:textfile={kf}:fontsize={SIZE}:fontcolor=0x191724:"
                f"y_align=font:x={x + 14}:y={text_y}:{on}"
            )
            x += width + 28
        tf = f"{out_dir}/cap{i}.txt"
        with open(tf, "w") as f:
            f.write(c["text"])
        parts.append(
            f"drawtext=fontfile={FONT}:textfile={tf}:fontsize={SIZE}:fontcolor=0xe0def4:"
            f"y_align=font:x={x}:y={text_y}:{on}"
        )
    with open(f"{out_dir}/captions.ffscript", "w") as f:
        f.write(",\n".join(parts) + "\n")
    poster = next(c for c in captions if c["text"] == POSTER_AFTER)
    with open(f"{out_dir}/poster.txt", "w") as f:
        f.write(f"{poster['end'] - 0.4:.2f}\n")
    with open(f"{out_dir}/band.txt", "w") as f:
        f.write(f"{BAND}\n")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
