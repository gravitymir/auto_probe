//! fcan-flash - прошить узел fcan_internal по внутренней шине через H723.
//!
//! ```text
//! fcan-flash [-p COM5] [-n 2] [--blank] [--no-go] [--dry] прошивка.elf|.bin
//! ```

use std::process::ExitCode;
use std::time::{Duration, Instant};

use fcan_flash::{FLASH, Image, Link, Options, flash};

/// VID:PID консоли bus-master (embassy-usb, как в usb-cdc).
const VID: u16 = 0xc0de;
const PID: u16 = 0xcafe;

const USAGE: &str = "\
fcan-flash [-p ПОРТ] [-n УЗЕЛ] [--blank] [--no-go] [--dry] ФАЙЛ

  ФАЙЛ       ELF из cargo build (или .bin с начала флеша 0x08000000)
  -p ПОРТ    консоль мастера H723 (COM5); без -p - ищется по USB c0de:cafe
  -n УЗЕЛ    адрес узла на шине, по умолчанию 2 - вольтметр
  --blank    узел уже в загрузчике (чистый кристалл) - команду BOOT не слать
  --no-go    не запускать прошивку, оставить узел в загрузчике
  --dry      только показать, что будет записано";

struct Args {
    port: Option<String>,
    node: u8,
    blank: bool,
    go: bool,
    dry: bool,
    file: String,
}

fn args() -> Result<Args, String> {
    let mut a = Args { port: None, node: 2, blank: false, go: true, dry: false, file: String::new() };
    let mut it = std::env::args().skip(1);
    while let Some(s) = it.next() {
        match s.as_str() {
            "-p" => a.port = Some(it.next().ok_or("-p ПОРТ")?),
            "-n" => {
                a.node = it.next().and_then(|n| n.parse().ok()).filter(|&n| (1..16).contains(&n)).ok_or("-n 1..15")?
            }
            "--blank" => a.blank = true,
            "--no-go" => a.go = false,
            "--dry" => a.dry = true,
            "-h" | "--help" => return Err(USAGE.into()),
            f if !f.starts_with('-') && a.file.is_empty() => a.file = f.into(),
            _ => return Err(format!("непонятно: {s}\n\n{USAGE}")),
        }
    }
    if a.file.is_empty() {
        return Err(USAGE.into());
    }
    Ok(a)
}

fn find_port() -> Result<String, String> {
    let ports = serialport::available_ports().map_err(|e| format!("список портов: {e}"))?;
    let found: Vec<_> = ports
        .into_iter()
        .filter(|p| matches!(&p.port_type, serialport::SerialPortType::UsbPort(u) if u.vid == VID && u.pid == PID))
        .collect();
    match found.as_slice() {
        [p] => Ok(p.port_name.clone()),
        [] => Err("мастер H723 не найден по USB (c0de:cafe) - укажите -p ПОРТ".into()),
        _ => Err(format!(
            "несколько портов c0de:cafe ({}) - укажите -p",
            found.iter().map(|p| p.port_name.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

fn run() -> Result<(), String> {
    let a = args()?;
    let img = Image::load(&a.file)?;
    let (first, count) = img.pages();
    let chunks = img.chunks().count();
    println!(
        "{}: {:#010x}..{:#010x}, {} байт, страницы {}..{}, записей по 256 байт: {}",
        a.file,
        img.start,
        img.end(),
        img.data.len(),
        first,
        first + count - 1,
        chunks
    );
    if img.start != FLASH {
        println!("внимание: образ начинается не с начала флеша - узел с него не стартует");
    }
    if a.dry {
        return Ok(());
    }

    let name = match a.port {
        Some(p) => p,
        None => find_port()?,
    };
    let mut port = serialport::new(&name, 115_200)
        .timeout(Duration::from_millis(50))
        .open()
        .map_err(|e| format!("{name}: {e}"))?;
    // embassy-usb CDC: без DTR часть терминалов не получает данные
    let _ = port.write_data_terminal_ready(true);
    println!("мастер: {name}");

    let mut link = Link::new(port);
    link.other = Box::new(|l| println!("  | {l}"));
    link.settle();

    let t = Instant::now();
    let mut last = 0;
    flash(
        &mut link,
        &img,
        &Options { node: if a.blank { 0 } else { a.node }, go: a.go },
        &mut |s| println!("{s}"),
        &mut |done, all| {
            let pct = done * 100 / all;
            if pct / 10 != last / 10 || done == all {
                println!("записано {done}/{all} ({pct} %)");
                last = pct;
            }
        },
    )?;
    println!("готово за {:.1} с", t.elapsed().as_secs_f32());
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
