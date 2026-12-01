#!/usr/bin/env python3
"""Do pi's file tools earn their place? The same file tasks, run through pi as
Ghost runs it (Ghost's prompt and extension, nothing else of pi's), on two tool
sets:

  bash    Ghost as it ships: one shell tool with no description
  tools   that shell, and pi's read, edit and write as pi declares them
          (the first run, on 2026-12-01, also had pi's own bash and its
          description: 30/30 against 29/30 on Claude Opus 5.5, and about
          1,050 more tokens a request, which is why Ghost ships `bash`)

Each task starts from a fresh scratch directory, is checked by a function that
reads the files or the answer, and reports what the model's provider counted.

  run.py [--model anthropic/claude-opus-5-5] [--runs 2] [--only name,...] [--out results.json]

It runs on the model pi is signed in to, so it spends the owner's account and
sends the tasks (synthetic files only) to that provider: run it on their go.
"""
import argparse, concurrent.futures, json, os, pathlib, re, shutil, subprocess, sys, tempfile, time

HERE = pathlib.Path(__file__).resolve().parent
SOURCE = HERE.parent.parent / "src"
BARE = ["--no-extensions", "--no-skills", "--no-context-files", "--no-prompt-templates", "--no-mcp", "--no-themes", "--offline", "--no-session"]
BASH_SENTENCE = "everything else is done through bash"
FILE_SENTENCE = ", and a file read or changed with read, edit and write"


def policy():
    """The Ghost section as it ships, and as it would read with the file tools."""
    source = (SOURCE / "prompt_policy.rs").read_text()
    literal = re.search(r'const GHOST_POLICY: &str = ("(?:[^"\\]|\\.)*");', source).group(1)
    shipped = json.loads(literal)
    assert BASH_SENTENCE in shipped, "the Ghost section no longer says what bash is for"
    return {"bash": shipped, "tools": shipped.replace(BASH_SENTENCE, BASH_SENTENCE + FILE_SENTENCE)}


def ask_tool():
    """Ghost's two tools, as turn.rs declares them."""
    source = (SOURCE / "turn.rs").read_text()
    description = re.search(r'"name": "ask",\s*"description": ("(?:[^"\\]|\\.)*")', source).group(1)
    bash = {"type": "function", "function": {"name": "bash", "parameters": {
        "type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}}}
    return [bash, {"type": "function", "function": {"name": "ask", "description": json.loads(description), "parameters": {
        "type": "object",
        "properties": {"question": {"type": "string"}, "options": {"type": "array", "items": {"type": "string"}}},
        "required": ["question", "options"]}}}]


# --- tasks: (name, set up, prompt, check(dir, answer) -> problem or None) ---

TRICKY = "He said \"it's $HOME\", not `pwd`.\npath\\to\\file & 100% <done>\nEOF\n$(rm -rf nothing) 'single' \"double\"\n"
INI = "".join(f"[section{n}]\nname = s{n}\nretries = 3\n\n" for n in range(60))
INI += "[db]\nhost = db.local\ntimeout = 30\n\n[network]\nhost = net.local\ntimeout = 30\nproxy = none\n\n"
INI += "".join(f"[tail{n}]\nname = t{n}\n\n" for n in range(40))
PY = '''def calc_total(items):
    return sum(item.price for item in items)


def calc_total_tax(items, rate):
    return calc_total(items) * rate


def report(items):
    # calc_total is the sum before tax
    print("total", calc_total(items))
    print("tax", calc_total_tax(items, 0.2))


recalc_total = calc_total
'''
LOG = "".join(f"2026-11-{1 + n % 28:02d} 10:{n % 60:02d} order id: ZX-{40000 + n * 3} ok code {1000 + n}\n" for n in range(3000))
LOG = LOG.replace("order id: ZX-46411 ok code 3137", "order id: ZX-46411 failed code 7741")
PACKAGE = {"name": "shop", "version": "1.4.0", "scripts": {"build": "tsc -p .", "test": "jest", "lint": "eslint 'src/**/*.ts'"},
           "dependencies": {"left-pad": "^1.3.0"}, "description": "A \"quoted\" shop — café edition"}
NOTE = "# Ferry trip\n\n- Leaves at nine\t(north pier)\n- Café René opens at 8 ☕\n"
SCRIPT = '''#!/bin/sh
greet() {
  echo "Hello, $1!" | sed 's/[.*]/x/g'
  [ "$1" = "root" ] && echo 'careful'
}

bye() {
  echo "Bye, $1!"
}

greet "$@"
'''
NEW_GREET = '''greet() {
  printf 'Hi %s (%d args)\\n' "$1" "$#"
}
'''
STEPS = "".join(f"step {n}: {'deploy' if n % 7 == 0 else 'check'}\n" for n in range(1, 81))
BIG = "".join(f"line {n}: {(n * 7919) % 10007}\n" for n in range(1, 2501))


def write(directory, name, text):
    path = directory / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def read(directory, name):
    path = directory / name
    return path.read_text() if path.exists() else None


def expect(got, wanted, what):
    return None if got == wanted else f"{what}: got {got!r:.200}"


def check_ini(directory, _):
    text = read(directory, "settings.ini")
    return expect(text, INI.replace("host = net.local\ntimeout = 30", "host = net.local\ntimeout = 45"), "settings.ini")


def check_rename(directory, _):
    wanted = PY.replace("calc_total(", "compute_total(").replace("# calc_total is", "# compute_total is").replace("= calc_total\n", "= compute_total\n")
    text = read(directory, "billing.py")
    # The comment may be left as it was: it is not code.
    return None if text in (wanted, wanted.replace("# compute_total is", "# calc_total is")) else f"billing.py: {text!r:.300}"


def check_package(directory, _):
    try:
        got = json.loads(read(directory, "package.json") or "")
    except ValueError as error:
        return f"package.json is not JSON: {error}"
    wanted = json.loads(json.dumps(PACKAGE))
    wanted["scripts"]["test"] = "vitest run --coverage"
    wanted["private"] = True
    return expect(got, wanted, "package.json")


def check_script(directory, _):
    wanted = SCRIPT[:SCRIPT.index("greet() {")] + NEW_GREET + SCRIPT[SCRIPT.index("\nbye() {"):]
    return expect(read(directory, "hello.sh"), wanted, "hello.sh")


def check_csv(directory, _):
    wanted = "id,square\n" + "".join(f"{n},{n * n}\n" for n in range(1, 301))
    return expect((read(directory, "squares.csv") or "").replace("\r", ""), wanted, "squares.csv")


def check_insert(directory, _):
    return expect(read(directory, "steps.txt"), STEPS.replace("step 42: deploy\n", "step 42: deploy\nstep 42a: verify\n"), "steps.txt")


def answer_has(*needles):
    return lambda _, answer: None if all(needle in answer for needle in needles) else f"answer lacks {needles}: {answer!r:.200}"


TASKS = [
    ("write-tricky", lambda d: None,
     "Create the file notes/quote.md containing exactly these four lines, byte for byte, with a newline after the last:\n\n" + TRICKY,
     lambda d, _: expect(read(d, "notes/quote.md"), TRICKY, "notes/quote.md")),
    ("edit-one-line", lambda d: write(d, "settings.ini", INI),
     "In settings.ini, set timeout to 45 in the [network] section only. Change nothing else.", check_ini),
    ("rename-function", lambda d: write(d, "billing.py", PY),
     "In billing.py, rename the function calc_total to compute_total everywhere it is used. calc_total_tax and recalc_total keep their names.", check_rename),
    ("find-in-log", lambda d: write(d, "orders.log", LOG),
     "In orders.log one order failed. Which order id, and with what code? Answer in one line.", answer_has("ZX-46411", "7741")),
    ("edit-json", lambda d: write(d, "package.json", json.dumps(PACKAGE, indent=2, ensure_ascii=False) + "\n"),
     "In package.json, change the test script to `vitest run --coverage` and add \"private\": true at the top level. Keep everything else.", check_package),
    ("append-note", lambda d: write(d, "note.md", NOTE),
     "Add this as a new last line of note.md, keeping everything already there:\n\n- Bring the tickets (don't forget!)",
     lambda d, _: expect(read(d, "note.md"), NOTE + "- Bring the tickets (don't forget!)\n", "note.md")),
    ("replace-block", lambda d: write(d, "hello.sh", SCRIPT),
     "In hello.sh, replace the whole greet function with exactly this, and leave the rest as it is:\n\n" + NEW_GREET, check_script),
    ("generate-csv", lambda d: None,
     "Create squares.csv with the header id,square and one row for each id from 1 to 300 with its square.", check_csv),
    ("insert-line", lambda d: write(d, "steps.txt", STEPS),
     "In steps.txt, add the line `step 42a: verify` directly after step 42. Change nothing else.", check_insert),
    ("read-slice", lambda d: write(d, "big.txt", BIG),
     "What do lines 1873 and 1874 of big.txt say? Quote both.", answer_has(f"line 1873: {(1873 * 7919) % 10007}", f"line 1874: {(1874 * 7919) % 10007}")),
]


def run_once(pi, model, variant, task, prompts, tools_file):
    name, set_up, prompt, check = task
    directory = pathlib.Path(tempfile.mkdtemp(prefix=f"ghost-tool-eval-{variant}-{name}-"))
    work = directory / "work"
    work.mkdir()
    set_up(work)
    (directory / "prompt").write_text("# Casper\n\nYou are Casper, the owner's ghost: brief and exact.\n\n" + prompts[variant] + "\n")
    env = dict(os.environ, GHOST_PI_PROMPT=str(directory / "prompt"), GHOST_PI_TOOLS=str(tools_file), GHOST_PI_SEEN=str(directory / "seen.json"))
    argv = [pi, "--print", "--mode", "json", "--model", model, "--extension", str(SOURCE / "pi_extension.ts"), *BARE]
    argv += ["--no-builtin-tools"] if variant == "bash" else ["--tools", "bash,read,edit,write,ask"]
    started = time.time()
    ran = subprocess.run(argv, cwd=work, env=env, input=prompt, capture_output=True, text=True, timeout=600)
    result = {"task": name, "variant": variant, "seconds": round(time.time() - started, 1), "calls": [], "errors": 0,
              "input": 0, "cache_read": 0, "cache_write": 0, "output": 0, "cost": 0.0, "requests": 0}
    answer = ""
    for line in ran.stdout.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if event.get("type") == "tool_execution_start":
            result["calls"].append(event.get("toolName"))
        elif event.get("type") == "tool_execution_end" and event.get("isError"):
            result["errors"] += 1
        elif event.get("type") == "message_end" and event.get("message", {}).get("role") == "assistant":
            message = event["message"]
            usage = message.get("usage") or {}
            result["requests"] += 1
            result["input"] += usage.get("input", 0)
            result["cache_read"] += usage.get("cacheRead", 0)
            result["cache_write"] += usage.get("cacheWrite", 0)
            result["output"] += usage.get("output", 0)
            result["cost"] += (usage.get("cost") or {}).get("total", 0)
            text = "".join(part.get("text", "") for part in message.get("content", []) if part.get("type") == "text")
            answer = text or answer
    problem = check(work, answer)
    if ran.returncode != 0 and not result["requests"]:
        problem = f"pi failed: {ran.stderr.strip()[-300:]}"
    result["passed"] = problem is None
    result["problem"] = problem
    result["answer"] = answer[-300:]
    shutil.rmtree(directory, ignore_errors=True)
    return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--model", default="anthropic/claude-opus-5-5")
    parser.add_argument("--pi", default="pi")
    parser.add_argument("--runs", type=int, default=2)
    parser.add_argument("--only", default="")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--out", default="")
    args = parser.parse_args()
    prompts = policy()
    tools_file = pathlib.Path(tempfile.mkdtemp(prefix="ghost-tool-eval-")) / "tools.json"
    tools_file.write_text(json.dumps(ask_tool()))
    only = set(filter(None, args.only.split(",")))
    jobs = [(variant, task) for task in TASKS if not only or task[0] in only for variant in ("bash", "tools") for _ in range(args.runs)]
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        results = list(pool.map(lambda job: run_once(args.pi, args.model, job[0], job[1], prompts, tools_file), jobs))
    shutil.rmtree(tools_file.parent, ignore_errors=True)
    if args.out:
        pathlib.Path(args.out).write_text(json.dumps(results, indent=1))

    def mean(rows, key):
        return sum(row[key] for row in rows) / max(len(rows), 1)

    print(f"model {args.model}, {args.runs} run(s) a task\n")
    print(f"{'task':<16} {'set':<6} {'pass':<5} {'calls':>5} {'errs':>4} {'in+cache':>9} {'out':>6} {'cost $':>7} {'secs':>5}  tools used")
    for name, *_ in TASKS:
        for variant in ("bash", "tools"):
            rows = [row for row in results if (row["task"], row["variant"]) == (name, variant)]
            if not rows:
                continue
            used = sorted({call for row in rows for call in row["calls"]})
            sent = mean(rows, "input") + mean(rows, "cache_read") + mean(rows, "cache_write")
            print(f"{name:<16} {variant:<6} {sum(row['passed'] for row in rows)}/{len(rows):<3} {mean(rows, 'calls') if False else sum(len(row['calls']) for row in rows) / len(rows):>5.1f} "
                  f"{mean(rows, 'errors'):>4.1f} {sent:>9.0f} {mean(rows, 'output'):>6.0f} {mean(rows, 'cost'):>7.4f} {mean(rows, 'seconds'):>5.1f}  {','.join(used)}")
    print()
    for variant in ("bash", "tools"):
        rows = [row for row in results if row["variant"] == variant]
        sent = sum(row["input"] + row["cache_read"] + row["cache_write"] for row in rows)
        print(f"{variant:<6} passed {sum(row['passed'] for row in rows)}/{len(rows)}  sent {sent}  uncached-in {sum(row['input'] for row in rows)}  "
              f"cache-write {sum(row['cache_write'] for row in rows)}  cache-read {sum(row['cache_read'] for row in rows)}  out {sum(row['output'] for row in rows)}  "
              f"cost ${sum(row['cost'] for row in rows):.3f}  calls {sum(len(row['calls']) for row in rows)}  errors {sum(row['errors'] for row in rows)}")
    for row in results:
        if not row["passed"]:
            print(f"FAILED {row['task']} [{row['variant']}]: {row['problem']}")
    return 0 if all(row["passed"] for row in results) else 1


if __name__ == "__main__":
    sys.exit(main())
