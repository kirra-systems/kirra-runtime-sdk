use kirra_r2cp::link::{lab3::Decision, SerialLink};
use nix::sys::termios::BaudRate;
use std::{env, io::{self, Read, Write}, path::{Path, PathBuf}, process::ExitCode};

fn run() -> Result<(),Box<dyn std::error::Error>> {
    let device=PathBuf::from(env::args_os().nth(1).ok_or("missing serial path")?);
    let pty=device.parent()==Some(Path::new("/dev/pts")) &&
        device.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.parse::<u32>().is_ok());
    if !pty { return Err("unexpected device path".into()); }
    let mut input=io::stdin().lock();
    let mut root=[0;32];
    let mut expected=[0;32];
    input.read_exact(&mut root)?;
    input.read_exact(&mut expected)?;
    let mut link=SerialLink::open(&device,Some(BaudRate::B115200))?;
    if !link.is_exclusive() || link.peer().is_some() { return Err("unconfirmed exclusive port".into()); }
    link.configure_bench_port()?;
    println!("ARMED UNREADY 115200 8N1 EXCLUSIVE");
    io::stdout().flush()?;
    let mut trigger=[0];
    input.read_exact(&mut trigger)?;
    if trigger!=[b'H'] { return Ok(()); }
    link.align_reopen()?;
    match link.lab3_identify(&root,&expected)? {
        Decision::Ready(digest,key) if link.peer().is_some() => {
            let hex:String=digest.iter().map(|b|format!("{b:02x}")).collect();
            println!("READY LAB3 {hex}");
            // HP emulation runs slower than wall time. The PTY fixture starts
            // the timed capture only when the genuine guest frames are buffered.
            io::stdout().flush()?;
            input.read_exact(&mut trigger)?;
            if trigger != [b'S'] { return Err("missing bench capture trigger".into()); }
            link.monitor_encoders(&key)?;
        },
        Decision::ImageMismatch(_) => return Err("UNREADY IMAGE_MISMATCH".into()),
        _ => return Err("UNREADY: peer was not confirmed".into()),
    }
    Ok(())
}
fn main() -> ExitCode {
    match run() {
        Ok(())=>ExitCode::SUCCESS,
        Err(e)=>{ eprintln!("STOP {e}"); ExitCode::FAILURE }
    }
}
