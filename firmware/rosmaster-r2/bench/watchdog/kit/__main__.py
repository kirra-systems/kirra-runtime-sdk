"""Flash, check and roll back the watchdog bench image on one board (see README.txt)."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import resource
import subprocess
import sys
import zipfile

from layout import pins_for, require
from update import WORK, inputs, restore, transact

def main():
    os.umask(0o077)
    resource.setrlimit(resource.RLIMIT_CORE,(0,0))
    parser=argparse.ArgumentParser()
    parser.add_argument('mode',choices=['stage','update','verify','resume','restore'])
    mode=parser.parse_args().mode
    kit=Path(sys.argv[0]).resolve()
    with zipfile.ZipFile(kit) as bundle:
        board=json.loads(bundle.read('board.json'))
    if mode=='stage':
        from stage import stage
        stage(kit,board['jetson'])
        return
    import hardware
    from hardware import Rom, inactive, reconnect
    require(kit==WORK/'update.zip' and os.getuid()!=0,'Run the staged update.zip, not as root')
    hardware.usb_path=board['usb_path']
    pins=pins_for(board)
    # Shared with the other kits for this board.
    lock=os.open(Path.home()/board['provision_dir'],os.O_DIRECTORY)
    try:
        fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        app,stock=inputs(board,pins)
        inactive()
        if mode=='update':
            require(not (WORK/'intent.json').exists(),'Saved intent exists. Keep this ROM session and use verify')
        else:
            require((WORK/'intent.json').is_file(),'No saved write intent')
        subprocess.run(['sudo','-v'],check=True)
        if mode in ('update','restore'):
            input('M1, M4 and steering unplugged: hold BOOT, tap/release RESET, release BOOT, then press Enter: ')
            subprocess.run(['udevadm','settle','--timeout=15'],check=True)
            rom=Rom()
            rom.probe(resume=False)
        else:
            rom=reconnect()
        if mode=='restore':
            restore(rom,WORK,stock,pins)
        else:
            transact(rom,WORK,mode,app,stock,pins)
    finally:
        os.close(lock)

try:
    main()
except (Exception,KeyboardInterrupt) as exc:
    sys.exit(f'STOP: {exc}. Keep power stable and all three actuators unplugged. Leave RESET alone.')
