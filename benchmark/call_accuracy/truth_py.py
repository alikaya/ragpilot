"""truth_py.py <project> <out.json> — every definition and the calls that reach
it, according to pyright's go-to-definition."""
import ast, json, os, subprocess, sys
root=os.path.realpath(sys.argv[1]); here=os.path.dirname(os.path.realpath(__file__))
files=subprocess.check_output(['git','ls-files','*.py'],cwd=root,text=True).split()
p=subprocess.Popen(['node',here+'/node_modules/pyright/langserver.index.js','--stdio'],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL)
nid=0
def send(m):
    b=json.dumps({'jsonrpc':'2.0',**m}).encode(); p.stdin.write(b'Content-Length: %d\r\n\r\n'%len(b)+b); p.stdin.flush()
def recv():
    n=0
    while True:
        l=p.stdout.readline().strip()
        if not l: break
        if l.lower().startswith(b'content-length'): n=int(l.split(b':')[1])
    return json.loads(p.stdout.read(n))
def req(method,params):
    global nid; nid+=1; me=nid; send({'id':me,'method':method,'params':params})
    while True:
        m=recv()
        if m.get('id')==me and 'method' not in m: return m.get('result')
        if 'method' in m and 'id' in m:
            r=[{} for _ in m['params']['items']] if m['method']=='workspace/configuration' else None
            send({'id':m['id'],'result':r})
uri='file://'+root
req('initialize',{'processId':None,'rootUri':uri,'workspaceFolders':[{'uri':uri,'name':'r'}],'capabilities':{'workspace':{'configuration':True}}})
send({'method':'initialized','params':{}})
defs={}; sites=[]
for f in files:
    src=open(os.path.join(root,f),encoding='utf-8').read()
    try: tree=ast.parse(src)
    except SyntaxError: continue
    send({'method':'textDocument/didOpen','params':{'textDocument':{'uri':uri+'/'+f,'languageId':'python','version':1,'text':src}}})
    lines=src.split('\n')
    def walk(n,c):
        for ch in ast.iter_child_nodes(n):
            if isinstance(ch,(ast.FunctionDef,ast.AsyncFunctionDef,ast.ClassDef)):
                defs[(f,ch.lineno)]={'name':ch.name,'container':c,'path':f,'line':ch.lineno,'col':lines[ch.lineno-1].index(ch.name,ch.col_offset+(5 if isinstance(ch,ast.ClassDef) else 3)),'calls':[]}
                walk(ch, ch.name if isinstance(ch,ast.ClassDef) else '')
            else:
                if isinstance(ch,ast.Call):
                    fn=ch.func
                    if isinstance(fn,ast.Name): sites.append((f,fn.lineno,fn.col_offset,fn.id,lines))
                    elif isinstance(fn,ast.Attribute): sites.append((f,fn.end_lineno,fn.end_col_offset-1,fn.attr,lines))
                walk(ch,c)
    walk(tree,'')
for i,(f,l,c,name,lines) in enumerate(sites):
    c=len(lines[l-1].encode()[:c].decode(errors='ignore'))
    r=req('textDocument/definition',{'textDocument':{'uri':uri+'/'+f},'position':{'line':l-1,'character':c}}) or []
    if isinstance(r,dict): r=[r]
    hit=set()
    for d in r:
        u=d.get('uri') or d.get('targetUri'); rg=d.get('range') or d.get('targetSelectionRange')
        if not u.startswith(uri+'/'): continue
        k=(u[len(uri)+1:],rg['start']['line']+1)
        if k in defs and defs[k]['col']==rg['start']['character']: hit.add(k)
    # pyright may send Foo() to __init__: count it for the class
    extra={(k[0],d['line']) for k in hit if defs[k]['name'] in('__init__','__new__') for d in defs.values() if d['path']==k[0] and d['name']==defs[k]['container']}
    for k in hit|extra:
        if defs[k]['name'] in('__init__','__new__') and name not in('__init__','__new__'): continue
        defs[k]['calls'].append({'path':f,'line':l,'name':name})
p.kill(); out=list(defs.values()); json.dump(out,open(sys.argv[2],'w'))
print(root.split('/')[-1],'definitions',len(out),'called',sum(bool(d['calls']) for d in out),'calls',sum(len(d['calls']) for d in out),'call sites',len(sites))
