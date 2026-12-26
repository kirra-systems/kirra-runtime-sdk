"""Checks for the 256 KiB R2 main-flash layout."""
import hashlib
from dataclasses import dataclass

PAGE = 2048
SIZE = 256 * 1024
BASE = 0x08000000
KEY = SIZE - 2 * PAGE
COUNTER = SIZE - PAGE
PAGES = tuple(range(11))
LIMIT = 11 * PAGE
APP_LEN = 16764
DRIVE_LEN = 21128
ERASED = b'\xff' * PAGE

def require(ok, message):
    if not ok:
        raise ValueError(message)

def sha(data):
    return hashlib.sha256(data).hexdigest()

def used_slots(page):
    require(len(page) == PAGE, 'Short journal')
    n = len(page.rstrip(b'\xff'))
    require(n % 2 == 0 and page == bytes(n) + ERASED[n:], 'Malformed boot journal')
    return n // 2

def journal_for(used):
    require(type(used) is int and 0 <= used <= PAGE//2, 'Invalid boot count')
    return bytes(2*used) + ERASED[2*used:]

@dataclass(frozen=True)
class Pins:
    app: str
    drive: str
    stock: str
    provision: str

WATCHDOG = 'daa91fd2c9ba994fe4f4ecf390365107cf597e8d70d1500c39d7b5420bd4941e'
DRIVE = 'e8e34c7fd239b7c4d19b76a2b5bb7c3232962cb6ed32b618e3a506fe13b74152'
NAME = 'kirra-r2-watchdog-' + WATCHDOG[:8]

def pins_for(board):
    """The images this kit handles, and this board's own fingerprints from board.json."""
    return Pins(WATCHDOG, DRIVE, board['stock_sha256'], board['provision_sha256'])

def validate_source(before, stock, pins):
    require(len(before) == SIZE and len(stock) == SIZE and sha(stock) == pins.stock,
            'Full 256 KiB source and pinned stock image required')
    # The drive bench image was written over pages 0-10 and left the stock bytes after it.
    require(sha(before[:DRIVE_LEN]) == pins.drive,
            'Installed application is not the Snapper drive bench image (e8e34c7f)')
    kept = DRIVE_LEN
    require(before[kept:KEY] == stock[kept:KEY], 'Preserved stock region differs')
    require(sha(before[KEY:COUNTER]) == pins.provision, 'Board provision fingerprint differs')
    n = used_slots(before[COUNTER:])
    require(0 < n < PAGE//2, 'Journal is blank or has no remaining boot slot')
    return n

def verify(before, after, app, pins):
    require(len(after) == len(before) == SIZE, 'Full readback missing')
    require(len(app) == APP_LEN and sha(app) == pins.app and after[:APP_LEN] == app,
            'Watchdog image readback mismatch')
    require(after[APP_LEN:LIMIT] == before[APP_LEN:LIMIT], 'Bytes after the image changed')
    require(after[KEY:COUNTER] == before[KEY:COUNTER] and sha(after[KEY:COUNTER]) == pins.provision,
            'Provision page changed or mismatched')
    require(after[COUNTER:] == before[COUNTER:], 'Counter page changed')
    require(after == app + before[APP_LEN:], 'Unexpected byte outside application')
    return used_slots(after[COUNTER:])
