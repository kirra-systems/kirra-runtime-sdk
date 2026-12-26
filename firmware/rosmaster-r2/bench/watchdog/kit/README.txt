Snapper watchdog bench image (R2-RS-014) | all three cables unplugged

Installs snapper_bench_watchdog 0.1.0, 16764 bytes, SHA-256
daa91fd2c9ba994fe4f4ecf390365107cf597e8d70d1500c39d7b5420bd4941e,
over the drive bench image e8e34c7f only. It refuses a board running anything else.
The kit and the image are built from firmware/rosmaster-r2/bench/watchdog.
It has no command that moves a motor or the steering.
RECORD below is this board's provision record on the Jetson.
What it does and how to read the result: bench/watchdog/README.md.

FLASH
1. On the workstation:   python3 -I KIT.zip stage
2. Unplug M1, M4 and steering. Keep power stable.
3. On the Jetson:
     sudo systemctl stop kirra-consumer.service
     cd ~/kirra-r2-watchdog-daa91fd2
     python3 -I ~/kirra-r2-watchdog-daa91fd2/update.zip update
   Follow the BOOT and RESET prompt, then type FLASH when asked.
4. Wait for PASS BEFORE RESET. Only then press RESET.

TEST (same folder, cables still unplugged; stop snapper_monitor.py if it runs)
     python3 -I watchdog_bench.py \
       --sha256 daa91fd2c9ba994fe4f4ecf390365107cf597e8d70d1500c39d7b5420bd4941e \
       --provision RECORD
Five tries use five boot slots. Keep the whole output.

ROLL BACK (whatever the result)
     python3 -I ~/kirra-r2-watchdog-daa91fd2/update.zip restore
Follow the BOOT and RESET prompt and type RESTORE. It puts back the exact bytes that
were on the board and compares all 262144 bytes. After PASS BEFORE RESET press RESET,
then check with the drive bench image's digest:
     python3 -I drive_bench.py identify \
       --sha256 e8e34c7fd239b7c4d19b76a2b5bb7c3232962cb6ed32b618e3a506fe13b74152 \
       --provision RECORD

IF FLASHING STOPS
Leave RESET alone and keep the power on. Run the same command with verify in place of
update. If the write itself was cut short, use resume. Follow the prompt and type
REENTER if asked. If restore is cut short, run restore again. Hold BOOT whenever power
returns. Do not delete intent.json or before-pages-0-10.bin.
