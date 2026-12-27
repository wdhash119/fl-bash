#!/usr/bin/env python3
"""flash-sh 内建 jq 对照测试。
用法：run.py <flash-sh> [--regen]
每条用例 = (jq 参数列表, stdin)。flash-sh 用 `FLASH_SH_JQ=builtin flash-sh -c 'jq "$@"' jq <参数>` 跑内建 jq，
比较 stdout 和退出码：
  - 沙箱里有真 jq：和真 jq 当场比（同时也和 expected.json 比，防止预期文件过期）；
  - 没有真 jq：只和 expected.json（由 jq-1.7 生成）比。
--regen：用真 jq 重新生成 expected.json。"""
import json, os, shutil, subprocess, sys

HERE = os.path.dirname(os.path.abspath(__file__))
DOC = '{"a":{"b":[1,2,{"c":"x"}]},"n":null,"t":true,"s":"hi","num":1.50,"big":100000000000000000000,"e":1e2,"arr":[3,1,2],"objs":[{"k":"b","v":2},{"k":"a","v":1},{"k":"c","v":3}]}'
CASES = [
    (["."], DOC),
    (["-c", "."], DOC),
    ([".a.b"], DOC),
    ([".a.b[0]"], DOC),
    ([".a.b[2].c"], DOC),
    ([".a.b[-1]"], DOC),
    ([".a.b[9]"], DOC),
    ([".arr[]"], DOC),
    ([".[]"], '[1,"a",null,{"x":[]}]'),
    ([".a[]?"], '{"a":5}'),
    ([".a[]?"], '{"a":[1,2]}'),
    ([".missing.deeper"], DOC),
    ([".a.b | length"], DOC),
    (["length"], '"héllo"'),
    (["map(length)"], '[[1,2],"abc",{"a":1},null,-5]'),
    (["keys"], DOC),
    (["-c", "keys"], '[5,6,7]'),
    ([".objs | map(.k)"], DOC),
    (["-c", ".objs[] | select(.v >= 2)"], DOC),
    (["-c", ".objs | map(select(.k != \"a\"))"], DOC),
    ([".arr | map(. * 10)"], DOC),
    (["-r", ".s, .a.b[2].c"], DOC),
    (["-r", ".a"], DOC),
    ([".s, .num, .big, .e"], DOC),
    ([".num + 0, .big + 0, .e + 0"], DOC),
    (["-c", "[.arr[] | . + 1]"], DOC),
    (["-c", "{k: .s, n: .num}"], DOC),
    (["-c", "{s, t}"], DOC),
    (["-c", ".arr[] , \"lit\", 42, true, null"], DOC),
    (["-n", "1, 2.5, \"x\""], ""),
    (["-n", "-c", "[1e17+0, 1e16+0, 0.00001+0, 0.0001+0, 1/3, 12345678901234567890+0]"], ""),
    (["-e", ".n"], DOC),
    (["-e", ".t"], DOC),
    (["-e", ".arr[] | select(. > 5)"], DOC),
    (["-s", "-c", "."], '1 2\n{"a":3}'),
    (["-s", "length"], '1 2 3'),
    (["-c", "."], '1 [2] {"x":"y"}\n"z"'),
    (["--arg", "who", "bob", "-c", "{name: $who}"], "null"),
    (["--argjson", "v", "{\"q\":[1]}", "-c", "$v.q"], "null"),
    (["-rc", ".objs[] | select(.k == $k) | .v", "--arg", "k", "c"], DOC),
    ([".a.b[0] < .a.b[1], .s == \"hi\", null < false, [1] > {}"], DOC),
    (["-c", ".[] | select(type == \"number\")"], '[1,"2",3,null]'),
    ([".t and .n, .t or .n, (.n | not)"], DOC),
    ([".n // \"dflt\""], DOC),
    (["."], '"esc \\" \\\\ \\n \\t \\u0001 \\u007f é / \\ud83d\\ude00"'),
    (["."], '[]'),
    (["."], '{}'),
    (["-c", "."], '{"a":[],"b":{},"c":[{}]}'),
    (["."], '{"dup":1,"x":2,"dup":3}'),
    (["."], '[-0, 0.0, 1.0, 1e-7, 123e-8, -1.5E+3]'),
    ([".a"], '5'),
    ([".[0]"], '{"a":1}'),
    ([".[]"], '3'),
    (["."], '{"a":1'),
    (["."], '[1,2] garbage'),
    # nesting limits (jq 1.7: parse depth 256, deeper output printed as <skipped: too deep>)
    (["-c", "length"], "[" * 256 + "]" * 256),
    (["-c", "length"], "[" * 257 + "]" * 257),
    (["-c", "."], '{"a":' * 128 + "1" + "}" * 128),
    (["-c", "."], '{"a":' * 129 + "1" + "}" * 129),
    (["-c", "length"], '{"a":' * 127 + "[[]]" + "}" * 127),
    (["-c", "length"], '{"a":' * 127 + "[[[]]]" + "}" * 127),
    (["-c", "length"], "[" + '{"a":' * 127 + '{"bb":1}' + "}" * 127 + "]"),
    (["-c", "length"], '[{"a":' * 86 + "1" + "}]" * 86),
    (["-c", "[.]|[.]|[.]"], "[" * 255 + "1" + "]" * 255),
    (["[.]|[.]"], "[" * 256 + "]" * 256),
    (["-c", "[.]|" * 100 + "length"], "1"),
    # errors part-way: outputs before the error are printed; exit status follows the last input
    (["-c", ".[] | .x"], '[{"x":1},3,{"x":2}]'),
    ([".+1"], '"a" 3'),
    ([".+1"], '3 "a"'),
    (["-e", "select(.==1)"], '2 1'),
    (["-e", "select(.==9)"], 'null 2'),
    (["-e", "select(.==false)"], 'false 2'),
    (["-e", ".+1, empty"], '"a" 2'),
    (["-c", "."], '1 {'),
    (["-c", ".[]?, \"after\""], '5'),
    (["-c", "(.a)? | .b"], '{"a":3}'),
    (["-n", "empty"], ''),
    (["-en", "empty"], ''),
    (["-c", "map(select(.a?))"], '[1,{"a":true},{"a":false}]'),
    (["has(\"a\"), has(\"z\")"], '{"a":null}'),
    (["-c", "map(type)"], '[1,"a",null,true,[],{}]'),
    (["add"], '[1,2,3.5]'),
    (["-c", "add"], '[[1],[2]]'),
    ([".a + .b, .a - .b, .a * .b, .a / .b, .a % .b"], '{"a":7,"b":2}'),
    (["-c", ".[] | keys"], '[{"b":1,"a":2},{}]'),
    (["-r", ".[]"], '["x\\ny", 1, null, "\\u00e9"]'),
    (["."], '"raw\ttab"'),
    (["-c", "."], '{"a" : [ 1 , 2 ] }'),
    (["."], '\ufeff[1]'),
    (["-c", ".[\"a\"], .[\"b c\"], .\"b c\""], '{"a":1,"b c":2}'),
    (["-c", ".a, .b", "-"], '{"a":1,"b":2}'),
    # -j / --join-output, to_entries / from_entries / with_entries (0.1.1)
    (["-j", ".[]"], '["a", 1, "b\\n", null, {"x":1}]'),
    (["--join-output", ".s, .num"], DOC),
    (["-jc", ".objs[]"], DOC),
    (["-j", "."], '{"a":[1,2]}'),
    (["-r", "-j", ".objs[] | .k"], DOC),
    (["-c", "to_entries"], '{"b":1,"a":{"x":[2]},"c":null}'),
    (["-c", "to_entries"], '["x","y"]'),
    (["-c", "to_entries"], '{}'),
    (["to_entries"], '5'),
    (["-c", "from_entries"], '[{"key":"a","value":1},{"key":"b","value":2}]'),
    (["-c", "from_entries"], '[{"k":"a","v":1},{"name":"b","value":2},{"Name":"c","v":3},{"K":"d","value":4},{"Key":"e","value":5}]'),
    (["-c", "from_entries"], '[{"key":1,"value":"n"},{"key":true,"value":"t"},{"key":null,"value":"z"},{"key":false,"value":"f"}]'),
    (["-c", "from_entries"], '[{"key":"a","value":1},{"key":"a","value":2},{"key":"b"}]'),
    (["-c", "from_entries"], '[{"name":"a","value":1},{"Name":"b","value":2},{"Key":"c","value":3},{"key":"d","value":false,"v":1}]'),
    (["-c", "from_entries"], '[{"k":"a","value":1}]'),
    (["-c", "from_entries"], '[{"K":"a","value":1}]'),
    (["-c", "from_entries"], '[{"key":true,"value":"t"}]'),
    (["-c", "from_entries"], '[{"key":false,"value":"f"}]'),
    (["-c", "from_entries"], '[{"k":false,"name":"n"},{"key":"a","v":3},{"key":"b","value":null,"v":3}]'),
    (["-c", "from_entries"], '[null]'),
    (["-c", "from_entries"], '["s"]'),
    (["-c", "from_entries"], '[]'),
    (["from_entries"], '[1]'),
    (["from_entries"], '{"a":1}'),
    (["-c", "with_entries(select(.value > 1))"], '{"a":1,"b":2,"c":3}'),
    (["-c", "with_entries({key: .value, value: .key})"], '{"a":"x","b":"y"}'),
    (["-c", "with_entries(.)"], '{"z":1,"a":2}'),
    (["-c", "with_entries(.key)"], '{"a":1}'),
    (["-r", "to_entries[] | .key, .value"], '{"p":"q","r":"s"}'),
    (["-c", "to_entries | from_entries"], DOC),
    (["-c", "[.objs[] | {key: .k, value: .v}] | from_entries"], DOC),
    (["-c", "with_entries(select(.key != \"a\"))"], '[10,20]'),
    # update-assignment |= = += -= *= /= %= //= (0.1.2)
    (["-c", ".a |= . + 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a |= empty"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr[] |= empty"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr[] |= . * 10"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a |= (.,.)"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a += (1,2)"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a.b.c = 5"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".x[2] = 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a = (.b, 3)"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".[]? += 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", "(.a,.b) |= .+1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a //= 3"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".n //= 7"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".new //= \"d\""], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", "with_entries(.value += 1)"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr |= map(. + 1)"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr[-1] = 9"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr[-9] = 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".n.x = 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", "select(.a) |= 3"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a |= . * 2"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".b -= 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".b *= 3"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".b /= 4"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".b %= 2"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".o.p.q += 41"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".o[\"p\"].q = \"s\""], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr[1,2] = 0"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr[] |= select(. != 2)"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr | .[0] = 5"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", "[.arr[] | . += 1]"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".s |= . + \"y\""], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a = .b"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a |= length"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".s += 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", "(.a | length) = 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a = 1 | .b = 2"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a |= 1 // 2"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr[] += 1 | .arr"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", "(.missing.deep) = true"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".[\"k\"] |= 4"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".a |= .x"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", "(.a, .a) += 1"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", ".arr |= .[1]"], "{\"a\":1,\"b\":2,\"n\":null,\"s\":\"x\",\"arr\":[1,2,3],\"o\":{\"p\":{\"q\":1}}}"),
    (["-c", "with_entries(.value |= . * 2)"], '{"a":1}'),
    (["-c", ".[] |= empty"], '[1,2,3]'),
    (["-c", "to_entries | map(.value += 1) | from_entries"], '{"a":1,"b":2}'),
    (["\"\\(.a)\""], '{"a":1}'),
    (["-c", ".a.b[1:2]"], DOC),
    (["if . then 1 else 2 end"], '1'),
    (["tostring"], '1'),
    (["reduce .[] as $x (0; . + $x)"], '[1,2]'),
    ([".. | numbers"], '[1]'),
    ([".[] as $x | $x"], '[1]'),
    (["@csv"], '[1]'),
]

# Syntax we deliberately do not support: only "exit 3 + jq: error: unsupported" is required.
UNSUPPORTED = [
    (["def f: .; f"], '1'),
    (["-c", ".a ?// .b"], '{}'),
]
OPT_UNSUPPORTED = [
    (["--stream", "."], '1'),
]

def run_flash(fsh, args, stdin):
    env = dict(os.environ, FLASH_SH_JQ="builtin", LC_ALL="C.UTF-8")
    p = subprocess.run([fsh, "-c", 'jq "$@"', "jq"] + args, input=stdin.encode(), capture_output=True, env=env, timeout=20)
    return p.stdout.decode("utf-8", "replace"), p.returncode, p.stderr.decode("utf-8", "replace")

def run_real(jq, args, stdin):
    p = subprocess.run([jq] + args, input=stdin.encode(), capture_output=True, timeout=20)
    out = p.stdout.decode("utf-8", "replace")
    if os.name == "nt":
        out = out.replace("\r\n", "\n")
    return out, p.returncode

def main():
    fsh = sys.argv[1]
    regen = "--regen" in sys.argv
    expected_only = "--expected-only" in sys.argv
    real = None if expected_only else shutil.which("jq")
    exp_path = os.path.join(HERE, "expected.json")
    expected = json.load(open(exp_path, encoding="utf-8")) if os.path.exists(exp_path) else {}
    if regen:
        if not real:
            sys.exit("--regen needs a real jq on PATH")
        ver = subprocess.run([real, "--version"], capture_output=True, text=True).stdout.strip()
        out = {"_jq": ver}
        for args, stdin in CASES:
            o, rc = run_real(real, args, stdin)
            out[json.dumps([args, stdin])] = [o, rc]
        json.dump(out, open(exp_path, "w", encoding="utf-8"), indent=1, ensure_ascii=False)
        print(f"wrote {exp_path} ({len(CASES)} cases, {ver})")
        return
    ok = 0
    fails = []
    for args, stdin in CASES:
        key = json.dumps([args, stdin])
        o, rc, err = run_flash(fsh, args, stdin)
        refs = []
        if key in expected:
            refs.append(("expected", expected[key][0], expected[key][1]))
        if real:
            ro, rrc = run_real(real, args, stdin)
            refs.append(("real-jq", ro, rrc))
        bad = []
        for name, ro, rrc in refs:
            if (o, rc) != (ro, rrc):
                bad.append(name)
        if not refs:
            bad.append("no-reference")
        if bad:
            fails.append((args, stdin, o, rc, err, bad))
        else:
            ok += 1
    for args, stdin in UNSUPPORTED:
        o, rc, err = run_flash(fsh, args, stdin)
        if rc == 3 and err.startswith("jq: error: unsupported") and o == "":
            ok += 1
        else:
            fails.append((args, stdin, o, rc, err, ["unsupported: want exit 3"]))
    for args, stdin in OPT_UNSUPPORTED:
        o, rc, err = run_flash(fsh, args, stdin)
        if rc == 2 and "unsupported" in err:
            ok += 1
        else:
            fails.append((args, stdin, o, rc, err, ["unsupported option: want exit 2"]))
    total = len(CASES) + len(UNSUPPORTED) + len(OPT_UNSUPPORTED)
    for args, stdin, o, rc, err, bad in fails:
        print(f"FAIL {args} stdin={stdin[:40]!r} vs {bad}: rc={rc} out={o[:120]!r} err={err[:120]!r}")
    print(f"jq: {ok}/{total} passed" + (" (compared with real jq and expected.json)" if real else " (compared with expected.json)"))
    sys.exit(0 if not fails else 1)

main()
