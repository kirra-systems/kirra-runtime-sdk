from pathlib import Path
import re
import subprocess
import tempfile
import time
from layout import require as need, SIZE, LIMIT

usb_path = None  # set from board.json


def usb_identity():
    port = Path('/dev/myserial').resolve(strict=True)
    node = port.stat()
    tty = Path('/sys/class/tty',port.name,'device').resolve(strict=True)
    usb = next((p for p in (tty,*tty.parents) if (p/'idVendor').exists()),None)
    need(usb is not None and usb.name==usb_path and
         (usb/'idVendor').read_text().strip().lower()=='1a86' and
         (usb/'idProduct').read_text().strip().lower()=='7523',
         'Controller USB identity/path differs from the confirmed R2')
    return port,node.st_rdev,node.st_ino,usb,(usb/'devnum').read_text().strip()


def stable():
    end=time.monotonic()+15
    while time.monotonic()<end:
        try:
            first=usb_identity()
            time.sleep(0.75)
            if first==usb_identity(): return first
        except FileNotFoundError: time.sleep(0.2)
    raise RuntimeError('R2 USB alias did not settle')

def inactive():
    state=subprocess.check_output(['systemctl','show','kirra-consumer.service','-p','ActiveState','--value'],text=True).strip()
    need(state=='inactive','Stop kirra-consumer.service before opening the controller')

def free(ident):
    inactive()
    need(usb_identity()==ident,'R2 USB connection changed')
    owner=subprocess.run(['sudo','-n','/usr/bin/fuser',str(ident[0])],capture_output=True)
    need(owner.returncode==1 and not owner.stderr.strip(),'R2 port occupied or ownership check failed')

class NoSession(ValueError):
    """stm32flash got no usable answer from the ROM bootloader."""

class Rom:
    def __init__(self):
        self.ident=stable()

    def _run(self,args,*,resume=True,reading=False,timeout=240):
        free(self.ident)
        cmd=['sudo','-n','/usr/bin/stm32flash']
        if resume: cmd.append('-c')
        cmd.extend(['-b','57600',*args,str(self.ident[0])])
        proc=subprocess.run(cmd,stdin=subprocess.DEVNULL,capture_output=True,timeout=timeout)
        diagnostic=proc.stderr if reading else proc.stdout+proc.stderr
        if proc.returncode!=0:
            raise NoSession('Bootloader operation failed (exit '+str(proc.returncode)+'). Check the port and ROM session')
        need(re.search(rb'Device ID\s*:\s*0x0414\b',diagnostic) and
             re.search(rb'Version\s*:\s*0x22\b',diagnostic),'Unexpected bootloader identity')
        need(usb_identity()==self.ident,'R2 USB connection changed during operation')
        return proc.stdout

    def probe(self,resume=False):
        self._run([],resume=resume,timeout=15)

    def read_all(self):
        data=self._run(['-S','0x08000000:262144','-r','-'],reading=True)
        need(len(data)==SIZE,'Incomplete main-flash read')
        return data

    def program_pages(self, payload):
        need(len(payload)==LIMIT, 'Expected exactly eleven complete pages')
        with tempfile.TemporaryDirectory() as tmp:
            path=Path(tmp)/'pages-0-10.bin'
            path.write_bytes(payload)
            self._run(['-S','0x08000000:22528','-f','-w',str(path)])

def reconnect(prompt=input):
    """Rejoin the open ROM session, or start a new one after power loss.

    A restarted ROM needs the init byte, which stm32flash -c leaves out.
    """
    rom=Rom()
    try:
        rom.probe(resume=True)
        return rom
    except (NoSession,subprocess.TimeoutExpired):
        free(rom.ident)
    print('The ROM bootloader did not answer. Its session ended, or a write stopped partway.',flush=True)
    need(prompt('M1, M4 and steering unplugged: hold BOOT, tap/release RESET, release BOOT, then type REENTER: ').strip()=='REENTER','Cancelled')
    subprocess.run(['udevadm','settle','--timeout=15'],check=True)
    rom=Rom()
    rom.probe(resume=False)
    return rom
