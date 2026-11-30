//! H723 - мастер внутренней шины CAN FD (fcan_internal).
//!
//! Шина - на FDCAN2 (PB6 TX, PB5 RX, гребёнка J5), трансивер - второй модуль
//! can_probe. FDCAN1 по-прежнему смотрит в CAN машины. Протокол - крейт `fcan`
//! из fcan_internal (docs/PROTOCOL.md там же).
//!
//! Пока это стендовый инструмент: консоль по USB (CDC), в ней поиск узлов,
//! команды и разбор того, что узлы шлют сами. Команды - `help`.
#![no_std]
#![no_main]

use core::cell::RefCell;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicU8, Ordering};

use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_futures::join::join;
use embassy_stm32::can::{self, CanRx, CanTx, frame::FdFrame, frame::Header};
use embassy_stm32::peripherals::{FDCAN2, USB_OTG_HS};
use embassy_stm32::time::Hertz;
use embassy_stm32::usb::{self, Driver};
use embassy_stm32::{Config, bind_interrupts};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::pipe::Pipe;
use embassy_usb::Builder;
use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
use fcan::{Class, Command, Id, NodeInfo, Reply, VoltSample, WireKind, WireReport, node, op, volt_ch, volt_flag, wire_flag};
use heapless::String;
use {defmt_rtt as _, panic_probe as _};

mod bl;

bind_interrupts!(struct Irqs {
    OTG_HS => usb::InterruptHandler<USB_OTG_HS>;
    FDCAN2_IT0 => can::IT0InterruptHandler<FDCAN2>;
    FDCAN2_IT1 => can::IT1InterruptHandler<FDCAN2>;
});

/// Кадр на шину.
struct Out {
    id: u16,
    len: usize,
    data: [u8; 64],
}

static TX: Channel<CriticalSectionRawMutex, Out, 8> = Channel::new();
/// Текст для консоли: пишут задачи шины и разбор команд, читает USB.
static CONSOLE: Pipe<CriticalSectionRawMutex, 4096> = Pipe::new();
/// Узлы, ответившие на поиск, по адресу.
static NODES: Mutex<CriticalSectionRawMutex, RefCell<[Option<NodeInfo>; 16]>> = Mutex::new(RefCell::new([None; 16]));
static SEQ: AtomicU8 = AtomicU8::new(0);

type Line = String<200>;

/// Строку - в консоль; если хост не читает и буфер полон - теряется хвост.
fn say(s: &str) {
    let _ = CONSOLE.try_write(s.as_bytes());
    let _ = CONSOLE.try_write(b"\r\n");
}

macro_rules! say {
    ($($a:tt)*) => {{
        let mut l = Line::new();
        let _ = write!(l, $($a)*);
        say(&l);
    }};
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_stm32::init(clocks());
    info!("bus-master");

    // --- внутренняя шина: 250 кбит/с арбитраж, 1 Мбит/с данные, BRS (fcan_internal/docs/BUS.md)
    let mut cfg = can::CanConfigurator::new(p.FDCAN2, p.PB5, p.PB6, Irqs);
    cfg.set_bitrate(250_000);
    cfg.set_fd_data_bitrate(1_000_000, true);
    let (tx, rx, _props) = cfg.into_normal_mode().split();
    spawner.spawn(can_tx(tx).unwrap());
    spawner.spawn(can_rx(rx).unwrap());

    // --- консоль USB, как в usb-cdc
    let mut ep_out_buffer = [0u8; 256];
    let mut usb_config = usb::Config::default();
    usb_config.vbus_detection = false;
    let driver = Driver::new_fs(p.USB_OTG_HS, Irqs, p.PA12, p.PA11, &mut ep_out_buffer, usb_config);

    let mut config = embassy_usb::Config::new(0xc0de, 0xcafe);
    config.manufacturer = Some("auto_probe");
    config.product = Some("H723 bus master");
    config.serial_number = Some("0001");

    let mut config_descriptor = [0; 256];
    let mut bos_descriptor = [0; 256];
    let mut control_buf = [0; 64];
    let mut state = State::new();
    let mut builder = Builder::new(driver, config, &mut config_descriptor, &mut bos_descriptor, &mut [], &mut control_buf);
    let class = CdcAcmClass::new(&mut builder, &mut state, 64);
    let mut usb = builder.build();
    let (mut sender, mut receiver) = class.split();

    // узлы объявляются сами после включения, но мастер мог стартовать позже
    send(Id::new(Class::Discover, node::BROADCAST, 0), &[]).await;

    let writer = async {
        let mut buf = [0u8; 64];
        loop {
            sender.wait_connection().await;
            loop {
                let n = CONSOLE.read(&mut buf).await;
                if sender.write_packet(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    };
    let reader = async {
        let mut buf = [0u8; 64];
        // `bl w` - адрес и 256 байт в hex
        let mut line = [0u8; 640];
        let mut len = 0usize;
        loop {
            receiver.wait_connection().await;
            say("auto_probe H723 - мастер внутренней шины. help - команды");
            loop {
                let Ok(n) = receiver.read_packet(&mut buf).await else { break };
                for &b in &buf[..n] {
                    match b {
                        b'\r' | b'\n' => {
                            if len > 0 {
                                if let Ok(s) = core::str::from_utf8(&line[..len]) {
                                    run(s).await;
                                }
                                len = 0;
                            }
                        }
                        _ if len < line.len() => {
                            line[len] = b;
                            len += 1;
                        }
                        _ => len = 0,
                    }
                }
            }
        }
    };
    join(usb.run(), join(writer, reader)).await;
}

/// Такты как в usb-cdc (ядро 400 МГц от HSI), плюс кварц 25 МГц - на FDCAN:
/// битовое время шины должно совпадать с узлами, а их такт - от кварца.
fn clocks() -> Config {
    let mut config = Config::default();
    {
        use embassy_stm32::rcc::*;
        config.rcc.hsi = Some(HSIPrescaler::DIV1);
        config.rcc.csi = true;
        config.rcc.hse = Some(Hse { freq: Hertz(25_000_000), mode: HseMode::Oscillator });
        config.rcc.hsi48 = Some(Hsi48Config { sync_from_usb: true });
        config.rcc.pll1 = Some(Pll {
            source: PllSource::HSI,
            prediv: PllPreDiv::DIV4,
            mul: PllMul::MUL50,
            divp: Some(PllDiv::DIV2),
            divq: None,
            divr: None,
        });
        config.rcc.sys = Sysclk::PLL1_P;
        config.rcc.ahb_pre = AHBPrescaler::DIV2;
        config.rcc.apb1_pre = APBPrescaler::DIV2;
        config.rcc.apb2_pre = APBPrescaler::DIV2;
        config.rcc.apb3_pre = APBPrescaler::DIV2;
        config.rcc.apb4_pre = APBPrescaler::DIV2;
        config.rcc.voltage_scale = VoltageScale::Scale1;
        config.rcc.mux.usbsel = mux::Usbsel::HSI48;
        config.rcc.mux.fdcansel = mux::Fdcansel::HSE;
    }
    config
}

async fn send(id: Id, data: &[u8]) {
    send_raw(id.raw(), data).await;
}

/// Кадр с любым 11-битным идентификатором - для ПЗУ-загрузчика.
async fn send_raw(id: u16, data: &[u8]) {
    let mut o = Out { id, len: data.len(), data: [0; 64] };
    o.data[..data.len()].copy_from_slice(data);
    TX.send(o).await;
}

async fn command(to: u8, opc: u8, args: &[u8]) {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut b = [0u8; 64];
    let n = Command { op: opc, seq, args }.write(&mut b).unwrap_or(0);
    send(Id::new(Class::Command, to, 0), &b[..n]).await;
}

#[embassy_executor::task]
async fn can_tx(mut tx: CanTx<'static>) {
    loop {
        let o = TX.receive().await;
        let len = fcan::fd_len(o.len).unwrap_or(64);
        let Some(sid) = embedded_can::StandardId::new(o.id) else { continue };
        let Ok(frame) = FdFrame::new(Header::new_fd(sid.into(), len as u8, false, true), &o.data[..len]) else {
            continue;
        };
        tx.write_fd(&frame).await;
    }
}

#[embassy_executor::task]
async fn can_rx(mut rx: CanRx<'static>) {
    loop {
        let env = match rx.read_fd().await {
            Ok(e) => e,
            Err(e) => {
                warn!("шина: {}", e);
                say!("шина: ошибка {}", bus_error(e));
                continue;
            }
        };
        let frame = env.frame;
        let embedded_can::Id::Standard(sid) = *frame.id() else { continue };
        let n = (frame.header().len() as usize).min(frame.data().len());
        // узел в ПЗУ-загрузчике: его кадры - коды команд 0x00..0x92, не `fcan`
        if bl::ACTIVE.load(Ordering::Relaxed) && sid.as_raw() <= 0xff {
            bl::push(sid.as_raw(), &frame.data()[..n]);
            continue;
        }
        let Some(id) = Id::from_raw(sid.as_raw()) else { continue };
        frame_in(id, &frame.data()[..n]);
    }
}

fn bus_error(e: can::enums::BusError) -> &'static str {
    use can::enums::BusError::*;
    match e {
        Stuff => "stuff",
        Form => "form",
        Acknowledge => "нет ACK - на шине никого, или нет терминатора",
        BitRecessive | BitDominant => "bit",
        Crc => "crc",
        Software => "программная",
    }
}

/// Разбор входящего кадра - в строку консоли.
fn frame_in(id: Id, data: &[u8]) {
    let who = node_name(id.node);
    match id.class {
        Class::Discover if id.node != node::BROADCAST => {
            if let Ok(i) = NodeInfo::read(data) {
                NODES.lock(|t| t.borrow_mut()[(id.node & 0x0f) as usize] = Some(i));
                say_info(&i);
            }
        }
        Class::Reply => {
            let Ok(r) = Reply::read(data) else { return };
            if r.status != 0 {
                say!("{} [{}]: {} -> ошибка: {}", who, r.seq, op_name(r.op), status_name(r.status));
                return;
            }
            match r.op {
                op::INFO => {
                    if let Ok(i) = NodeInfo::read(r.data) {
                        say_info(&i);
                    }
                }
                op::VOLT_READ => {
                    if let Ok(s) = VoltSample::read(r.data) {
                        say_volt(&s);
                    }
                }
                op::VOLT_WIRE => {
                    if let Ok(w) = WireReport::read(r.data) {
                        say_wire(&w);
                    }
                }
                op::VOLT_ZERO => match r.data.first() {
                    Some(1) => say!("{}: ноль снят и записан во флеш", who),
                    _ => say!("{}: ноль снят, но во флеш не записан - после сброса снять заново", who),
                },
                _ => say!("{} [{}]: {} ок", who, r.seq, op_name(r.op)),
            }
        }
        Class::Measure if id.node == node::VOLT => match id.channel {
            volt_ch::DC => {
                if let Ok(s) = VoltSample::read(data) {
                    say_volt(&s);
                }
            }
            volt_ch::WIRE => {
                if let Ok(w) = WireReport::read(data) {
                    say_wire(&w);
                }
            }
            _ => {}
        },
        Class::Boot if id.channel == 1 => {
            bl::BOOTED.signal(id.node);
            say!("{}: ушёл в ПЗУ-загрузчик", who);
        }
        _ => {}
    }
}

fn node_name(a: u8) -> &'static str {
    match a {
        node::MASTER => "мастер",
        node::VOLT => "вольтметр",
        node::CAN_GW => "CAN-шлюз",
        node::LIN_GW => "LIN-шлюз",
        _ => "узел ?",
    }
}

fn op_name(o: u8) -> &'static str {
    match o {
        op::PING => "ping",
        op::INFO => "info",
        op::LED => "led",
        op::RESET => "reset",
        op::SILENT => "silent",
        op::VOLT_PERIOD => "period",
        op::VOLT_READ => "read",
        op::VOLT_ZERO => "zero",
        op::VOLT_WIRE => "wire",
        _ => "?",
    }
}

fn status_name(s: u8) -> &'static str {
    match s {
        1 => "неизвестная команда",
        2 => "плохие аргументы",
        3 => "занят",
        _ => "?",
    }
}

fn say_info(i: &NodeInfo) {
    let mut l = Line::new();
    let _ = write!(
        l,
        "{} (адрес {}), прошивка {}.{}.{}, протокол {}, uid ",
        node_name(i.node),
        i.node,
        i.fw[0],
        i.fw[1],
        i.fw[2],
        i.proto
    );
    for b in i.uid {
        let _ = write!(l, "{:02x}", b);
    }
    say(&l);
}

fn volts(mv: i32) -> f32 {
    mv as f32 / 1000.0
}

fn say_volt(s: &VoltSample) {
    let mut l = Line::new();
    let _ = write!(l, "U = {:.3} В  (опора {:.3} В, #{})", volts(s.mv), volts(s.vref_mv as i32), s.seq);
    if s.flags & volt_flag::OVER != 0 {
        let _ = write!(l, "  ВНЕ ДИАПАЗОНА");
    }
    if s.flags & volt_flag::NO_ZERO != 0 {
        let _ = write!(l, "  ноль не снят (zero)");
    }
    say(&l);
}

fn say_wire(w: &WireReport) {
    let mut l = Line::new();
    let _ = write!(l, "провод: ");
    // у постоянного уровни - это минимум и максимум, им хватает среднего
    let levels = !matches!(w.kind, WireKind::Zero | WireKind::Dc);
    let _ = match w.kind {
        WireKind::Zero => write!(l, "ноль - масса или обрыв ({:.2} В)", volts(w.mean_mv)),
        WireKind::Dc => write!(l, "постоянное {:.2} В", volts(w.mean_mv)),
        WireKind::Pwm => write!(l, "ШИМ {:.1} Гц, {:.1} %", w.rate as f32 / 1000.0, w.duty as f32 / 10.0),
        WireKind::Ac => write!(l, "переменное {:.1} Гц", w.rate as f32 / 1000.0),
        WireKind::CanH => write!(l, "CAN-H {:.1} кбит/с", w.rate as f32 / 1000.0),
        WireKind::CanL => write!(l, "CAN-L {:.1} кбит/с", w.rate as f32 / 1000.0),
        WireKind::Lin => write!(l, "LIN {:.1} кбит/с", w.rate as f32 / 1000.0),
        WireKind::KLine => write!(l, "K-line {:.1} кбит/с", w.rate as f32 / 1000.0),
        WireKind::Serial => write!(l, "данные {:.1} кбит/с", w.rate as f32 / 1000.0),
        WireKind::Unknown => write!(l, "непонятный сигнал, среднее {:.2} В", volts(w.mean_mv)),
    };
    if levels {
        let _ = write!(l, ", {:.1}..{:.1} В", volts(w.low_mv), volts(w.high_mv));
    }
    if w.flags & wire_flag::HELD != 0 {
        let _ = write!(l, " (сейчас молчит)");
    }
    if w.flags & wire_flag::NOISY != 0 {
        let _ = write!(l, " (с выбросами)");
    }
    if w.flags & wire_flag::OVER != 0 {
        let _ = write!(l, " ВНЕ ДИАПАЗОНА");
    }
    say(&l);
}

const HELP: &[&str] = &[
    "scan                 - поиск узлов",
    "nodes                - кто отвечал на поиск",
    "ping|info|reset N    - команда узлу с адресом N (2 - вольтметр)",
    "led N R G B          - цвет RGB узла (0 0 0 - вернуть узлу)",
    "boot N               - узел N в ПЗУ-загрузчик (прошивка по шине)",
    "period MS            - вольтметр шлёт U раз в MS мс (0 - стоп)",
    "read | zero | wire   - вольтметр: замер, снять ноль, что за провод",
    "bl ...               - прошивка узла по шине (утилита fcan-flash), bl - подробно",
];

const BL_HELP: &[&str] = &[
    "bl start N           - узел N в загрузчик и связь с ним (N=0 - узел уже там)",
    "bl erase FIRST COUNT - стереть страницы флеша (по 2 КБ у G0B1)",
    "bl w ADDR HEX        - записать до 256 байт и прочитать обратно (ADDR в hex)",
    "bl r ADDR LEN        - прочитать до 256 байт",
    "bl go [ADDR]         - запустить прошивку (08000000)",
    "bl stop              - бросить загрузчик, кадры снова как fcan",
    "ответ всегда одной строкой: bl ok ... | bl err ...",
];

async fn run(line: &str) {
    let mut w = line.split_ascii_whitespace();
    let cmd = w.next().unwrap_or("");
    if cmd == "bl" {
        return bl_run(w).await;
    }
    let mut nums = [0u32; 4];
    let mut k = 0;
    for t in w {
        if k == nums.len() {
            break;
        }
        let Ok(v) = t.parse::<u32>() else {
            say!("не число: {}", t);
            return;
        };
        nums[k] = v;
        k += 1;
    }
    let arg = |i: usize| (i < k).then(|| nums[i]);
    let addr = |i: usize| arg(i).filter(|&a| a < 16).map(|a| a as u8);
    match cmd {
        "help" | "?" => HELP.iter().for_each(|s| say(s)),
        "scan" => {
            NODES.lock(|t| *t.borrow_mut() = [None; 16]);
            send(Id::new(Class::Discover, node::BROADCAST, 0), &[]).await;
            say("поиск отправлен");
        }
        "nodes" => {
            let list = NODES.lock(|t| *t.borrow());
            let mut any = false;
            for i in list.iter().flatten() {
                say_info(i);
                any = true;
            }
            if !any {
                say("никто не отвечал - scan");
            }
        }
        "ping" | "info" | "reset" => match addr(0) {
            Some(n) => {
                let o = match cmd {
                    "ping" => op::PING,
                    "info" => op::INFO,
                    _ => op::RESET,
                };
                command(n, o, &[]).await;
            }
            None => say("нужен адрес узла: 2 - вольтметр"),
        },
        "led" => match (addr(0), arg(1), arg(2), arg(3)) {
            (Some(n), Some(r), Some(g), Some(b)) => command(n, op::LED, &[r as u8, g as u8, b as u8]).await,
            _ => say("led N R G B"),
        },
        "boot" => match addr(0) {
            Some(n) if n != node::BROADCAST => send(Id::new(Class::Boot, n, 0), &fcan::BOOT_MAGIC).await,
            _ => say("boot N - только одному узлу"),
        },
        "period" => match arg(0) {
            Some(ms) if ms <= u16::MAX as u32 => command(node::VOLT, op::VOLT_PERIOD, &(ms as u16).to_le_bytes()).await,
            _ => say("period MS, 0..65535"),
        },
        "read" => command(node::VOLT, op::VOLT_READ, &[]).await,
        "zero" => command(node::VOLT, op::VOLT_ZERO, &[]).await,
        "wire" => command(node::VOLT, op::VOLT_WIRE, &[]).await,
        _ => say("неизвестная команда, help"),
    }
}

type BlLine = String<600>;

fn bl_say(r: Result<BlLine, bl::Error>) {
    match r {
        Ok(t) if t.is_empty() => say("bl ok"),
        // длиннее строки `say!` (hex от `bl r`)
        Ok(t) => {
            let _ = CONSOLE.try_write(b"bl ok ");
            say(&t);
        }
        Err(e) => say!("bl err {}", e.text()),
    }
}

fn hex_u32(t: Option<&str>) -> Option<u32> {
    u32::from_str_radix(t?, 16).ok()
}

fn dec_u32(t: Option<&str>) -> Option<u32> {
    t?.parse().ok()
}

fn unhex(t: &str, out: &mut [u8]) -> Option<usize> {
    let b = t.as_bytes();
    if b.len() % 2 != 0 || b.len() / 2 > out.len() {
        return None;
    }
    for (i, p) in b.chunks(2).enumerate() {
        out[i] = u8::from_str_radix(core::str::from_utf8(p).ok()?, 16).ok()?;
    }
    Some(b.len() / 2)
}

/// Всем узлам: молчать `s` секунд (0 - снова говорить). Пока узел в
/// ПЗУ-загрузчике, чужой кадр на шине тот принял бы за команду. Кадр с адресом 0
/// (0x080) - не из кодов загрузчика, загрузчику его не шлём: только до `start`
/// и после `go`/`stop`.
async fn quiet(s: u16) {
    command(node::BROADCAST, op::SILENT, &s.to_le_bytes()).await;
    // ответы узлов - до того, как шина отойдёт загрузчику
    embassy_time::Timer::after_millis(50).await;
}

async fn bl_run<'a>(mut w: impl Iterator<Item = &'a str>) {
    let sub = w.next().unwrap_or("");
    let a1 = w.next();
    let a2 = w.next();
    let mut t = BlLine::new();
    let r = match sub {
        "start" => match dec_u32(a1).filter(|&n| n < 16) {
            Some(n) => {
                bl::stop();
                quiet(bl::SILENT_S).await;
                let booted = n == 0 || bl::boot(n as u8).await;
                async {
                    let v = bl::sync().await?;
                    let pid = bl::get_id().await?;
                    let _ = write!(t, "загрузчик v{}.{}, кристалл {:03x}", v >> 4, v & 0x0f, pid);
                    if !booted {
                        let _ = write!(t, " (узел не подтвердил BOOT - был уже в загрузчике?)");
                    }
                    Ok(t)
                }
                .await
            }
            None => return say("bl start N"),
        },
        "erase" => match (dec_u32(a1), dec_u32(a2)) {
            (Some(f), Some(c)) if c > 0 && f + c <= 256 => bl::erase(f as u16, c as u16).await.map(|_| t),
            _ => return say("bl erase FIRST COUNT"),
        },
        "w" => {
            let mut d = [0u8; 256];
            match (hex_u32(a1), a2.and_then(|h| unhex(h, &mut d))) {
                (Some(a), Some(n)) if n > 0 => bl::write_verify(a, &d[..n]).await.map(|_| t),
                _ => return say("bl w ADDR HEX - адрес кратен 8, до 256 байт"),
            }
        }
        "r" => match (hex_u32(a1), dec_u32(a2)) {
            (Some(a), Some(n)) if (1..=256).contains(&n) => {
                let mut d = [0u8; 256];
                bl::read(a, &mut d[..n as usize]).await.map(|_| {
                    for b in &d[..n as usize] {
                        let _ = write!(t, "{:02x}", b);
                    }
                    t
                })
            }
            _ => return say("bl r ADDR LEN"),
        },
        "go" => {
            let r = bl::go(hex_u32(a1).unwrap_or(0x0800_0000)).await;
            quiet(0).await;
            r.map(|_| t)
        }
        "stop" => {
            bl::stop();
            quiet(0).await;
            Ok(t)
        }
        _ => {
            BL_HELP.iter().for_each(|s| say(s));
            return;
        }
    };
    bl_say(r);
}
