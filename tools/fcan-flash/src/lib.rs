//! Образ прошивки и разговор с мастером H723 (bus-master, команды `bl`).
//!
//! Мастер сам говорит с ПЗУ-загрузчиком узла по шине; утилита только режет
//! образ на куски по 256 байт и шлёт их строками консоли:
//! `bl start N`, `bl erase FIRST COUNT`, `bl w ADDR HEX`, `bl go`. На каждую
//! мастер отвечает одной строкой `bl ok ...` или `bl err ...`.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

/// Флеш STM32G0B1CBT6: 128 КБ, страницы по 2 КБ.
pub const FLASH: u32 = 0x0800_0000;
pub const FLASH_SIZE: u32 = 128 * 1024;
pub const PAGE: u32 = 2048;
/// Последняя страница - настройки узла (ноль вольтметра): прошивка туда не
/// заходит, утилита её не стирает.
pub const APP_SIZE: u32 = FLASH_SIZE - PAGE;
/// Больше за одну запись загрузчик не берёт.
pub const CHUNK: usize = 256;

/// Образ с начала страницы; пустое место - 0xFF, как у стёртого флеша.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub start: u32,
    pub data: Vec<u8>,
}

impl Image {
    fn from_parts(parts: &[(u32, &[u8])]) -> Result<Image, String> {
        let lo = parts.iter().map(|p| p.0).min().ok_or("в файле нет данных для флеша")?;
        let hi = parts.iter().map(|p| p.0 + p.1.len() as u32).max().unwrap_or(lo);
        if lo < FLASH || hi > FLASH + APP_SIZE {
            return Err(format!(
                "образ {lo:#010x}..{hi:#010x} не во флеше узла {FLASH:#010x}..{:#010x}                  (последняя страница - настройки узла)",
                FLASH + APP_SIZE
            ));
        }
        let start = lo - (lo - FLASH) % PAGE;
        let mut data = vec![0xFF; (hi - start) as usize];
        for (a, d) in parts {
            let o = (a - start) as usize;
            data[o..o + d.len()].copy_from_slice(d);
        }
        Ok(Image { start, data })
    }

    /// Сырой `.bin` - с начала флеша.
    pub fn from_bin(bytes: &[u8]) -> Result<Image, String> {
        Image::from_parts(&[(FLASH, bytes)])
    }

    /// ELF из `cargo build`: загружаемые сегменты по физическому адресу (LMA) -
    /// `.data` лежит во флеше, хотя живёт в ОЗУ.
    pub fn from_elf(bytes: &[u8]) -> Result<Image, String> {
        use object::elf::PT_LOAD;
        use object::read::elf::{ElfFile32, ProgramHeader};
        let f = ElfFile32::<object::Endianness>::parse(bytes).map_err(|e| format!("не ELF: {e}"))?;
        let e = f.endian();
        let mut parts = Vec::new();
        for ph in f.elf_program_headers() {
            if ph.p_type(e) != PT_LOAD || ph.p_filesz(e) == 0 {
                continue;
            }
            let d = ph.data(e, bytes).map_err(|_| "битый сегмент ELF".to_string())?;
            parts.push((ph.p_paddr(e), d));
        }
        Image::from_parts(&parts)
    }

    pub fn load(path: &str) -> Result<Image, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        if path.to_ascii_lowercase().ends_with(".bin") { Image::from_bin(&bytes) } else { Image::from_elf(&bytes) }
    }

    pub fn end(&self) -> u32 {
        self.start + self.data.len() as u32
    }

    /// Страницы под образ: первая и сколько.
    pub fn pages(&self) -> (u32, u32) {
        ((self.start - FLASH) / PAGE, self.data.len().div_ceil(PAGE as usize) as u32)
    }

    /// Куски по 256 байт; сплошь 0xFF не пишем - после стирания там и так 0xFF.
    pub fn chunks(&self) -> impl Iterator<Item = (u32, &[u8])> {
        self.data
            .chunks(CHUNK)
            .enumerate()
            .map(|(i, c)| (self.start + (i * CHUNK) as u32, c))
            .filter(|(_, c)| c.iter().any(|&b| b != 0xFF))
    }
}

pub fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Консоль мастера: строка туда - строка `bl ok|err` обратно. Остальные строки
/// (узлы что-то прислали, приветствие) - в `other`.
pub struct Link<P> {
    port: P,
    buf: Vec<u8>,
    pub other: Box<dyn FnMut(&str)>,
}

impl<P: Read + Write> Link<P> {
    pub fn new(port: P) -> Self {
        Link { port, buf: Vec::new(), other: Box::new(|_| {}) }
    }

    fn line(&mut self, deadline: Instant) -> Result<String, String> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let l: Vec<u8> = self.buf.drain(..=i).collect();
                return Ok(String::from_utf8_lossy(&l).trim().to_string());
            }
            if Instant::now() > deadline {
                return Err("мастер не ответил".into());
            }
            let mut b = [0u8; 1024];
            match self.port.read(&mut b) {
                Ok(0) => {}
                Ok(n) => self.buf.extend_from_slice(&b[..n]),
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {}
                Err(e) => return Err(format!("порт: {e}")),
            }
        }
    }

    pub fn cmd(&mut self, c: &str, timeout: Duration) -> Result<String, String> {
        self.port.write_all(format!("{c}\r\n").as_bytes()).map_err(|e| format!("порт: {e}"))?;
        self.port.flush().ok();
        let deadline = Instant::now() + timeout;
        loop {
            let l = self.line(deadline)?;
            if l == "bl ok" {
                return Ok(String::new());
            } else if let Some(r) = l.strip_prefix("bl ok ") {
                return Ok(r.to_string());
            } else if let Some(r) = l.strip_prefix("bl err ") {
                return Err(r.to_string());
            } else if l.starts_with("bl ") {
                // подсказка по синтаксису - мастер не понял команду
                return Err(format!("мастер не понял «{c}»: {l}"));
            } else if !l.is_empty() {
                (self.other)(&l);
            }
        }
    }

    pub fn into_inner(self) -> P {
        self.port
    }

    /// Выбросить недочитанное (приветствие при подключении) и недописанную строку.
    pub fn settle(&mut self) {
        let _ = self.port.write_all(b"\r\n");
        let deadline = Instant::now() + Duration::from_millis(300);
        while let Ok(l) = self.line(deadline) {
            if !l.is_empty() {
                (self.other)(&l);
            }
        }
        self.buf.clear();
    }
}

pub struct Options {
    /// Адрес узла; 0 - узел уже в загрузчике (чистый кристалл).
    pub node: u8,
    /// Запустить прошивку после записи.
    pub go: bool,
}

/// Вся прошивка. `progress(сделано, всего)`, `say` - строки для человека.
pub fn flash<P: Read + Write>(
    link: &mut Link<P>,
    img: &Image,
    opt: &Options,
    say: &mut dyn FnMut(&str),
    progress: &mut dyn FnMut(usize, usize),
) -> Result<(), String> {
    let r = link.cmd(&format!("bl start {}", opt.node), Duration::from_secs(5))?;
    say(&format!("узел на связи: {r}"));

    let (first, count) = img.pages();
    say(&format!("стираю страницы {first}..{}", first + count - 1));
    link.cmd(&format!("bl erase {first} {count}"), Duration::from_millis(3000 + 100 * count as u64))
        .map_err(|e| format!("стирание: {e}"))?;

    let chunks: Vec<_> = img.chunks().collect();
    for (i, (a, c)) in chunks.iter().enumerate() {
        link.cmd(&format!("bl w {a:08x} {}", hex(c)), Duration::from_secs(3))
            .map_err(|e| format!("запись {a:#010x}: {e}"))?;
        progress(i + 1, chunks.len());
    }

    if opt.go {
        link.cmd(&format!("bl go {FLASH:08x}"), Duration::from_secs(3)).map_err(|e| format!("запуск: {e}"))?;
        say("прошивка запущена");
    } else {
        link.cmd("bl stop", Duration::from_secs(1))?;
        say("узел оставлен в загрузчике");
    }
    Ok(())
}
