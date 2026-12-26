import json
import os
import tempfile
from pathlib import Path

from layout import (APP_LEN, COUNTER, KEY, LIMIT, NAME, SIZE, require, sha,
                    validate_source, verify)

WORK = Path.home() / NAME

def publish(path, data):
    """Commit one new artifact durably without replacing existing evidence."""
    with tempfile.NamedTemporaryFile(dir=path.parent) as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
        try:
            os.link(f.name, path)
        except FileExistsError:
            require(path.is_file() and path.read_bytes()==data, f'Conflicting evidence: {path}')
    fd=os.open(path.parent, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)

def record(path, fields):
    publish(path,(json.dumps(fields,indent=2,sort_keys=True)+'\n').encode())

def inputs(board, pins):
    stage = Path.home() / board['provision_dir']
    stock_dir = Path.home() / board['stock_dir']
    app=(WORK/'watchdog.bin').read_bytes()
    require(len(app)==APP_LEN and sha(app)==pins.app,'Staged watchdog image mismatch')
    stock=(stock_dir/'stock-3.6-main-flash.bin').read_bytes()
    require(len(stock)==SIZE and sha(stock)==pins.stock and
            stock==(stock_dir/'verification-read.bin').read_bytes(),'Stock backup pair mismatch')
    require(sha((stage/'board-provision.bin').read_bytes())==pins.provision,
            'Staged provision fingerprint differs')
    return app,stock

def plan(before, app, stock, pins):
    used=validate_source(before,stock,pins)
    require(used>=4,'Journal predates confirmed boot 4')
    require(len(app)==APP_LEN and sha(app)==pins.app,'Watchdog image mismatch')
    return dict(source_sha256=sha(before), app_sha256=sha(app), used_before=used,
                provision_sha256=sha(before[KEY:COUNTER]), journal_sha256=sha(before[COUNTER:]),
                page10_tail_sha256=sha(before[APP_LEN:LIMIT]), pages=list(range(11)),
                expected_sha256=sha(app+before[APP_LEN:]))

def transact(rom, work, mode, app, stock, pins, prompt=input):
    intent=work/'intent.json'
    prefix=work/'before-pages-0-10.bin'
    receipt=work/'verified-before-reset.json'
    print('Reading all 262144 bytes from the ROM bootloader. Keep power stable.',flush=True)
    live=rom.read_all()
    require(len(live)==SIZE,'Incomplete live flash read')
    if mode=='update':
        require(not intent.exists() and not receipt.exists(),'Update already started; use verify in this ROM session')
        before=live
    else:
        require(intent.is_file(),'Missing pre-write intent')
        saved=prefix.read_bytes()
        require(len(saved)==LIMIT,'Missing original eleven-page prefix')
        before=saved+live[LIMIT:]
    meta=plan(before,app,stock,pins)
    if mode!='update':
        require(meta==json.loads(intent.read_text()),'Live flash outside pages 0–10 or saved intent differs')
    expected=app+before[APP_LEN:]
    if mode=='update' or (mode=='resume' and live!=expected):
        require(not receipt.exists(),'Previously verified. Refusing another write')
        print(f"Live boot slots consumed: {meta['used_before']}. Key page and original stock layout verified.",flush=True)
        require(prompt('M1, M4 and steering physically unplugged. Type FLASH to program pages 0–10: ').strip()=='FLASH','Cancelled')
        publish(prefix,before[:LIMIT])
        record(intent,meta)
        rom.program_pages(app+before[APP_LEN:LIMIT])
        print('Write finished. Reading all 262144 bytes again before RESET.',flush=True)
        live=rom.read_all()
    used=verify(before,live,app,pins)
    require(used==meta['used_before'] and sha(live)==meta['expected_sha256'],'Readback differs from pre-write plan')
    record(receipt,dict(**meta,result='PASS BEFORE RESET',full_readback_bytes=len(live),
                        readback_sha256=sha(live),used_after=used,expected_next_boot=used+1))
    print(f'PASS BEFORE RESET: all {len(live)} bytes verified; exact watchdog image {pins.app}.')
    print(f'Bytes after the image: {LIMIT-APP_LEN} bytes identical. Entire key page and journal identical. Boot slots {used} -> {used}.')
    print(f'Expected next application boot: {used+1}. Evidence: {receipt}')

def restore(rom, work, stock, pins, prompt=input):
    """Put back the drive bench image saved before the update. Safe to run again if cut short."""
    saved=(work/'before-pages-0-10.bin').read_bytes()
    meta=json.loads((work/'intent.json').read_text())
    require(len(saved)==LIMIT,'Missing original eleven-page prefix')
    print('Reading all 262144 bytes from the ROM bootloader. Keep power stable.',flush=True)
    live=rom.read_all()
    require(len(live)==SIZE,'Incomplete live flash read')
    # Checks the saved image, key page, stock region and journal before any write.
    expected=saved+live[LIMIT:]
    used=validate_source(expected,stock,pins)
    require(used>=meta['used_before'],'Journal went backwards')
    if live!=expected:
        require(prompt('M1, M4 and steering physically unplugged. Type RESTORE to put back the drive bench image: ').strip()=='RESTORE','Cancelled')
        rom.program_pages(saved)
        print('Write finished. Reading all 262144 bytes again before RESET.',flush=True)
        live=rom.read_all()
    require(live==expected,'Readback differs from the saved drive bench image')
    done=work/f'restored-at-boot-{used}'
    done.mkdir()
    for name in ('intent.json','before-pages-0-10.bin','verified-before-reset.json'):
        if (work/name).exists():
            os.rename(work/name,done/name)
    print(f'PASS BEFORE RESET: drive bench image restored, all {len(live)} bytes verified. Boot slots {used} -> {used}.')
    print(f'Expected next application boot: {used+1}. Saved update records: {done}')
