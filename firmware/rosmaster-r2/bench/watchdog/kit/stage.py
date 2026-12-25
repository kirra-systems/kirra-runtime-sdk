import subprocess
import sys
import shlex
import zipfile
from layout import APP_LEN, NAME, WATCHDOG, require as need, sha

def stage(kit, host):
    with zipfile.ZipFile(kit) as bundle:
        app=bundle.read('watchdog.bin')
        tool=bundle.read('drive_bench.py')
        bench=bundle.read('watchdog_bench.py')
    need(len(app)==APP_LEN and sha(app)==WATCHDOG,'Watchdog image in this kit is damaged')
    blob=kit.read_bytes()
    receive = """import hashlib,os,sys,tempfile
from pathlib import Path
os.umask(0o077)
work=Path.home()/NAME
work.mkdir(mode=0o700,exist_ok=True)
if work.is_symlink() or work.stat().st_uid!=os.getuid() or work.stat().st_mode & 0o077:
    sys.exit('Unexpected stage directory owner or permissions')
for name,n,digest in ITEMS:
    data=sys.stdin.buffer.read(n)
    if len(data)!=n or hashlib.sha256(data).hexdigest()!=digest: sys.exit('Transfer digest mismatch')
    dst=work/name
    with tempfile.NamedTemporaryFile(dir=work) as f:
        f.write(data); f.flush(); os.fsync(f.fileno())
        try: os.link(f.name,dst)
        except FileExistsError:
            if dst.is_symlink() or dst.read_bytes()!=data: sys.exit('Conflicting staged file: '+name)
print('PASS Jetson disk stage:',work,flush=True)
"""
    items=[('update.zip',len(blob),sha(blob)),('watchdog.bin',len(app),WATCHDOG),
           ('drive_bench.py',len(tool),sha(tool)),
           ('watchdog_bench.py',len(bench),sha(bench))]
    cmd='/usr/bin/python3 -I -c '+shlex.quote('ITEMS='+repr(items)+'\nNAME='+repr(NAME)+'\n'+receive)
    subprocess.run(['ssh','-T',host,cmd],input=blob+app+tool+bench,check=True)
