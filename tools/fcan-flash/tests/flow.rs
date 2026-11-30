//! Утилита против поддельного мастера: он ведёт модель флеша узла (стирание в
//! 0xFF, запись только по стёртому, как у настоящего флеша) - после прошивки
//! флеш должен совпасть с образом.

use std::collections::VecDeque;
use std::io::{self, Read, Write};

use fcan_flash::{APP_SIZE, FLASH, FLASH_SIZE, Image, Link, Options, PAGE, flash};

struct FakeMaster {
    flash: Vec<u8>,
    line: Vec<u8>,
    out: VecDeque<u8>,
    log: Vec<String>,
    started: bool,
    /// Ответить ошибкой на эту запись.
    fail_at: Option<u32>,
}

impl FakeMaster {
    fn new() -> Self {
        FakeMaster {
            flash: vec![0x5A; FLASH_SIZE as usize], // мусор от прошлой прошивки
            line: Vec::new(),
            out: VecDeque::new(),
            log: Vec::new(),
            started: false,
            fail_at: None,
        }
    }

    fn reply(&mut self, s: &str) {
        self.out.extend(s.bytes());
        self.out.extend(b"\r\n");
    }

    fn handle(&mut self, l: &str) {
        let w: Vec<&str> = l.split_whitespace().collect();
        if w.is_empty() {
            return;
        }
        self.log.push(w[..w.len().min(3)].join(" "));
        // узлы шлют своё вперемешку с ответами
        self.reply("вольтметр: U = 12.000 В");
        match w.as_slice() {
            ["bl", "start", _] => {
                self.started = true;
                self.reply("bl ok загрузчик v1.0, кристалл 467");
            }
            ["bl", "erase", f, c] if self.started => {
                let (f, c): (usize, usize) = (f.parse().unwrap(), c.parse().unwrap());
                let p = PAGE as usize;
                self.flash[f * p..(f + c) * p].fill(0xFF);
                self.reply("bl ok");
            }
            ["bl", "w", a, h] if self.started => {
                let a = u32::from_str_radix(a, 16).unwrap();
                if Some(a) == self.fail_at {
                    return self.reply("bl err прочитано не то, что записано");
                }
                assert_eq!(a % 8, 0);
                let d: Vec<u8> = (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect();
                assert!(d.len() <= 256);
                let o = (a - FLASH) as usize;
                for (i, b) in d.iter().enumerate() {
                    assert_eq!(self.flash[o + i], 0xFF, "запись по нестёртому {:#x}", a as usize + i);
                    self.flash[o + i] = *b;
                }
                self.reply("bl ok");
            }
            ["bl", "go", "08000000"] | ["bl", "stop"] if self.started => {
                self.started = false;
                self.reply("bl ok");
            }
            _ => self.reply("bl start N"),
        }
    }
}

impl Write for FakeMaster {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        for &c in b {
            if c == b'\n' || c == b'\r' {
                let l = String::from_utf8(std::mem::take(&mut self.line)).unwrap();
                self.handle(&l);
            } else {
                self.line.push(c);
            }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for FakeMaster {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if self.out.is_empty() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = b.len().min(self.out.len());
        for (i, c) in self.out.drain(..n).enumerate() {
            b[i] = c;
        }
        Ok(n)
    }
}

/// Похоже на прошивку: код, дыра из 0xFF (не пишется), `.data` в хвосте.
fn image() -> Image {
    let mut bin: Vec<u8> = (0..5000u32).map(|i| (i * 7 + 3) as u8).collect();
    bin.extend(std::iter::repeat_n(0xFF, 1024));
    bin.extend((0..300u32).map(|i| i as u8 ^ 0x55));
    Image::from_bin(&bin).unwrap()
}

fn run(m: FakeMaster, img: &Image, go: bool) -> (Result<(), String>, Link<FakeMaster>) {
    let mut link = Link::new(m);
    let r = flash(&mut link, img, &Options { node: 2, go }, &mut |_| {}, &mut |_, _| {});
    (r, link)
}

#[test]
fn flash_matches_image() {
    let img = image();
    let (r, link) = run(FakeMaster::new(), &img, true);
    r.unwrap();
    let m = link_inner(link);
    let o = (img.start - FLASH) as usize;
    assert_eq!(&m.flash[o..o + img.data.len()], &img.data[..]);
    // хвост последней страницы стёрт, дальше - нетронутый мусор
    let (first, count) = img.pages();
    let end = ((first + count) * PAGE) as usize;
    assert!(m.flash[o + img.data.len()..end].iter().all(|&b| b == 0xFF));
    assert_eq!(m.flash[end], 0x5A);
    assert_eq!(m.log.first().unwrap(), "bl start 2");
    assert_eq!(m.log.last().unwrap(), "bl go 08000000");
    // 6324 байта = 25 кусков; дыра 5000..6024 накрывает целиком три (5120..5888)
    assert_eq!(m.log.iter().filter(|l| l.starts_with("bl w")).count(), 22);
}

#[test]
fn write_error_stops() {
    let img = image();
    let mut m = FakeMaster::new();
    m.fail_at = Some(FLASH + 512);
    let (r, link) = run(m, &img, true);
    let e = r.unwrap_err();
    assert!(e.contains("0x08000200") && e.contains("не то"), "{e}");
    let m = link_inner(link);
    assert!(!m.log.iter().any(|l| l.starts_with("bl go")));
}

#[test]
fn no_go_leaves_bootloader() {
    let (r, link) = run(FakeMaster::new(), &image(), false);
    r.unwrap();
    assert_eq!(link_inner(link).log.last().unwrap(), "bl stop");
}

#[test]
fn rejects_image_outside_flash() {
    assert!(Image::from_bin(&vec![0; FLASH_SIZE as usize + 1]).is_err());
}

#[test]
fn settings_page_untouched() {
    // образ во всю разрешённую длину - последняя страница не стирается
    assert!(Image::from_bin(&vec![0; APP_SIZE as usize + 1]).is_err());
    let img = Image::from_bin(&vec![1; APP_SIZE as usize]).unwrap();
    let (r, link) = run(FakeMaster::new(), &img, true);
    r.unwrap();
    let m = link_inner(link);
    assert!(m.flash[APP_SIZE as usize..].iter().all(|&b| b == 0x5A));
}

#[test]
fn pages_cover_image() {
    let img = Image::from_bin(&[1; 2049]).unwrap();
    assert_eq!(img.pages(), (0, 2));
}

fn link_inner(l: Link<FakeMaster>) -> FakeMaster {
    l.into_inner()
}
