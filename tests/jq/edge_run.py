#!/usr/bin/env python3
"""Black-box differential test for ordinary jq filters and JSON streams."""
import argparse, concurrent.futures, json, itertools, os, random, subprocess, tempfile
from pathlib import Path

def make(seed):
    rnd=random.Random(seed)
    word=''.join(rnd.sample('abcdefghijklm',5))
    number=rnd.randint(3,19)
    rows={}
    def put(tag, options, f, data):
        command=tuple(options)+(f,)
        rows.setdefault((command,data),dict(tag=tag,args=list(command),stdin=data))
    def js(obj):return json.dumps(obj,separators=(',',':'),ensure_ascii=False)
    nums=["-0","-0.0","1e-324","5e-324","1e-308","1e308","1e309","-1e309","9007199254740991","9007199254740992","9007199254740993","9223372036854775807","9223372036854775808","18446744073709551615","0.10000000000000001","0.10000000000000002","-2.9","2.9",str(number)]
    for n, f in itertools.product(nums,['.','.+0','.*0','./2','.%2','.==0','.==9007199254740992','.>9007199254740992','length']):
        put('number/'+f,['-c'],f,n)
    for n,m in [('9007199254740992','9007199254740993'),('0.10000000000000001','0.10000000000000002'),('1e-324','0'),('1e309','1e308'),('9223372036854775807','9223372036854775808'),('-0','0'),('-2.9','1.5')]:
        for f in ['.a==.b','.a<.b','.a>.b','.a-.b','.a%.b','[.a,.b]','{a,b}']:
            put('number/pair/'+f,['-c'],f,'{"a":'+n+',"b":'+m+'}')
    streams=[
        '', ' \t\n', 'true false','false true','null 3','3 null','1 "x" 2','"x" 2','2 "x"',
        '[1]{"v":2}', '1 {"broken":', '1 }', 'null null', '1 2\n3', 'null false null', 'null 0 null',
        '"x" {"a":1} false', '1\n\n'+str(number)+'\n', js(word)+'\n2',
    ]
    for stdin,opt,f in itertools.product(streams,[['-c'],['-e','-c'],['-s','-c'],['-j'],['-e','-j']],[ '.', 'empty', 'false, true','true, false','select(type=="number")','select(. == null)','.+1','.a? // 0','type','length']):
        put('stream/'+f,opt,f,stdin)
    docs=[None,False,True,0,3,"","abc",word,[],[None],[False],{"a":None},{"a":False},{"a":0},{"a":{"b":4}},{"a":[1,None,False]},[1,{"a":True},[]],{"a":1,"b":2},[0,2,0,3,False,None]]
    fs=[
        '.a?', '.a?.b?', '.a[]?', '.a[]? // 9', '.a? // 0', '.[0]?', '.[-1]?', '.[-9]?', '.[]?', '[.[]?]',
        '[.[]? | .a?]', '.[]? | select(.a?)', 'has("a")', 'has(0)', 'keys', 'length','not',
        'map(.a?)','map(select(. != null))','map(. // 7)','add','to_entries','to_entries | from_entries',
        'with_entries(select(.value != null))','.[]? // 8','(.[]? // 8) // 9',
        '(.a?, .b?) // 1','(.a? // 1), (.b? // 2)','(.a?, .b?) and true','false and (.a.b)','true or (.a.b)',
        '.a? |= .', '.a |= empty','.a |= (. + 1)', '.a //= 2', '.a += 2','.[]? |= empty',
        '(.a,.b) |= (. // 0)','.a[2] = 1','.[-1] = 8','.[0] |= empty','(.a,.a) += 1',
    ]
    for d,f in itertools.product(docs,fs):
        put('data/'+f,['-c'],f,js(d))
    for d in [[1,2,3],[0,1,0,2,0],[False,True,False,True],[None,1,None,2],[number,1,number]]:
        for f in ['.[] |= empty','.[] |= select(. != 0)','.[] |= select(. != false)', '.[] |= select(. != null)',
                  '(.[0], .[1]) |= empty','(.[1], .[0]) |= empty','(.[0], .[0]) |= empty',
                  '.[0,1] |= empty','.[1,0] |= empty',
                  '.[0,1] |= (.+1, .+2)','.[0,1] = (7,8)','.[0,1] += (7,8)']:
            put('update/'+f,['-c'],f,js(d))
    for d in ['"\\u0000"','"\\u007f"','"e\\u0301"','"👨‍👩‍👧"', '"\\ud83d\\ude00"','"a\\u2028b"','"\\u0000a"','"éé"','"\\ufeff"']:
        for opt,f in itertools.product([['-c'],['-r'],['-j']],['.','length','. == ""','. + "x"']):
            put('unicode/'+f,opt,f,d)
    for d in ['{','[1,]','{"a":1,}','{"a":}','"missing','1e','--1','01','1+2','NaN','Infinity','1 truex','false ]','1\n[2,]\n3','"\\ud800"','"\\udc00"','"\\uZZZZ"','"a\x01b"']:
        for opt in [['-c'],['-e','-c'],['-s','-c']]:
            put('parse/input',opt,'.',d)
    for d in [[0,False,None,"",[],{},word],[None,False,True],[{"key":0,"value":1}],[{"key":False,"name":"on","value":number}],[{"key":None,"name":"on","Value":number}],[{"key":"x","Value":number}],[{"key":"x","value":False,"Value":number}],[{"Key":"x","value":2}],[{"key":"x","value":None,"Value":7}]]:
        for f in ['from_entries','to_entries','with_entries(.)','with_entries(.value |= empty)']:
            put('entry/'+f,['-c'],f,js(d))
    for value,opt in itertools.product(['','two spaces','中文','--','x=y',word],['--arg','--argjson']):
        for f in ['$k','{k:$k, length: ($k | length)}']:
            put('cli/'+opt,['-n','-c',opt,'k',value],f,'')
    for left,right,order,opt,f in itertools.product(
        ['1\n2\n','1\n{',None,js(word)+'\n'], ['3\n', None],
        [['one.json','two.json'],['two.json','one.json'],['one.json','-','two.json']],
        [['-c'],['-e','-c'],['-s','-c'],['-n','-c']], ['.', '.+1', 'select(type=="number")']
    ):
        files={n:v for n,v in [('one.json',left),('two.json',right)] if v is not None}
        command=opt+[f]+order
        key=(tuple(command),'4\n',tuple(files.items()))
        rows.setdefault(key,dict(tag='multifile/'+f,args=command,stdin='4\n',files=files))
    return list(rows.values())

def repository_cases():
    p=Path('tests/jq/expected.json')
    if not p.exists():
        return set()
    return {(tuple(args),data)
            for key in json.loads(p.read_text(encoding='utf-8')) if key != '_jq'
            for args,data in [json.loads(key)]}

def pack(b):
    try:return b.decode('utf-8')
    except UnicodeDecodeError:return {'hex':b.hex()}

def run(cmd,data,env,cwd=None):
    try:
        p=subprocess.run(cmd,input=data.encode(),capture_output=True,env=env,timeout=5,cwd=cwd)
        return {'rc':p.returncode,'stdout':pack(p.stdout),'stderr':pack(p.stderr)}
    except subprocess.TimeoutExpired:
        return {'rc':'timeout','stdout':'','stderr':''}

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--flash',required=True,type=Path)
    p.add_argument('--jq',required=True,type=Path)
    p.add_argument('--seed',default=761,type=int)
    p.add_argument('--json',required=True,type=Path)
    p.add_argument('--focused',type=Path)
    p.add_argument('--jobs',default=8,type=int)
    a=p.parse_args()
    flash=[str(a.flash.resolve()),'-c','jq "$@"','jq']
    jq=[str(a.jq.resolve())]
    env={'HOME': str(Path('/tmp')), 'PATH':'/usr/bin:/bin','LC_ALL':'C.UTF-8','LANG':'C.UTF-8','FLASH_SH_JQ':'builtin'}
    known=repository_cases()
    rows=([x for x in make(a.seed) if (tuple(x['args']),x['stdin']) not in known] if not a.focused
          else json.loads(a.focused.read_text(encoding='utf-8')))
    def case(c):
        if 'files' in c:
            with tempfile.TemporaryDirectory(prefix='jq-edge-') as tmp:
                for name,val in c['files'].items():
                    if Path(name).name!=name or name in ('.','..'):raise ValueError(name)
                    (Path(tmp)/name).write_bytes(val.encode())
                b=run(jq+c['args'],c['stdin'],env,tmp); f=run(flash+c['args'],c['stdin'],env,tmp)
        else:
            b=run(jq+c['args'],c['stdin'],env); f=run(flash+c['args'],c['stdin'],env)
        fields=[k for k in ('rc','stdout') if b[k]!=f[k]]
        if bool(b['stderr'])!=bool(f['stderr']):fields.append('stderr-presence')
        return dict(case=c,jq=b,flash=f,diff=fields)
    with concurrent.futures.ThreadPoolExecutor(a.jobs) as pool:
        results=list(pool.map(case,rows))
    a.json.write_text(json.dumps(dict(seed=a.seed,jq_version=subprocess.check_output(jq+['--version'],text=True).strip(),results=results),ensure_ascii=False,indent=2)+'\n',encoding='utf-8')
    fails=[d for d in results if d['diff']]
    print(len(results),len(fails),sum(d['flash']['rc']=='timeout' for d in fails))
    if a.focused:
        for d in fails: print(d['case']['tag'],','.join(d['diff']))
        raise SystemExit(int(bool(fails)))
if __name__=='__main__':main()
