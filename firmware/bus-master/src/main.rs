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
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, ThreadModeRawMutex};
use embassy_sync::channel::Channel;
use embassy_sync::pipe::Pipe;
use embassy_usb::Builder;
use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
use fcan::{
    Class, Command, Id, NodeInfo, Reply, ScopeChunk, ScopeHead, VoltSample, WireKind, WireReport, node, node_flag, op,
    scope_flag, volt_ch, volt_flag, wire_flag,
};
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
/// Адреса, на которых слышен двойник (бит на адрес): по двум номерам
/// кристалла на поиск или по флагу в `NodeInfo`. Сбрасывается поиском.
static TWINS: Mutex<CriticalSectionRawMutex, core::cell::Cell<u16>> = Mutex::new(core::cell::Cell::new(0));
/// Кто подтвердил последний SILENT (бит на адрес).
static SILENT_ACK: Mutex<CriticalSectionRawMutex, core::cell::Cell<u16>> = Mutex::new(core::cell::Cell::new(0));
/// Какому вольтметру идут read/zero/wire/period/scope (команда `volt N`).
static VOLT: AtomicU8 = AtomicU8::new(node::VOLT);

/// Осциллограмма, пока собирается и после: для `scope dump`.
struct Scope {
    head: Option<ScopeHead>,
    node: u8,
    got: usize,
    data: [i16; fcan::SCOPE_WINDOW],
}
// ThreadModeRawMutex: все обращения - из задач, прерывания не запрещаются на
// время разбора 8192 точек
static SCOPE: Mutex<ThreadModeRawMutex, RefCell<Scope>> =
    Mutex::new(RefCell::new(Scope { head: None, node: 0, got: 0, data: [0; fcan::SCOPE_WINDOW] }));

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

/// Вид узла по адресу: из его ответа на поиск, иначе - адрес по умолчанию.
fn kind_of(a: u8) -> u8 {
    match NODES.lock(|t| t.borrow()[(a & 0x0f) as usize]) {
        Some(i) if i.kind != 0 => i.kind,
        _ => a,
    }
}

/// Узел ответил на поиск. Тот же адрес, другой номер кристалла - двойник:
/// подсказать, как развести.
fn discovered(i: NodeInfo) {
    let a = (i.node & 0x0f) as usize;
    let (twin, free) = NODES.lock(|t| {
        let mut t = t.borrow_mut();
        let twin = t[a].filter(|o| o.uid != i.uid);
        // узел сменил адрес - старая запись не его
        for e in t.iter_mut() {
            if e.is_some_and(|o| o.uid == i.uid) {
                *e = None;
            }
        }
        t[a] = Some(i);
        let free = (2..16u8).find(|&n| t[n as usize].is_none() && !matches!(n, node::CAN_GW | node::LIN_GW));
        (twin, free)
    });
    say_info(&i);
    if twin.is_some() || i.flags & node_flag::ADDR_CONFLICT != 0 {
        TWINS.lock(|c| c.set(c.get() | 1 << a));
    }
    if let Some(o) = twin {
        let mut l = Line::new();
        let _ = write!(l, "!! на адресе {} два узла: ", a);
        uid_hex(&mut l, &o.uid);
        let _ = write!(l, " и ");
        uid_hex(&mut l, &i.uid);
        say(&l);
        let mut l = Line::new();
        let _ = write!(l, "   развести: addr ");
        uid_hex(&mut l, &i.uid);
        let _ = write!(l, " {}", free.unwrap_or(15));
        say(&l);
    } else if i.flags & node_flag::ADDR_CONFLICT != 0 {
        say!("!! узел на адресе {} слышит двойника - scan покажет оба номера кристалла", a);
    }
}

/// Разбор входящего кадра - в строку консоли.
fn frame_in(id: Id, data: &[u8]) {
    let who = Who(id.node);
    match id.class {
        Class::Discover if id.node != node::BROADCAST => {
            if let Ok(i) = NodeInfo::read(data) {
                discovered(i);
            }
        }
        Class::Reply => {
            let Ok(r) = Reply::read(data) else { return };
            // SILENT шлётся всем - ответы не печатаем, только отмечаем, кто замолчал
            if r.op == op::SILENT {
                if r.status == 0 {
                    SILENT_ACK.lock(|c| c.set(c.get() | 1 << (id.node & 0x0f)));
                }
                return;
            }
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
                        say_volt(id.node, &s);
                    }
                }
                op::VOLT_WIRE => {
                    if let Ok(w) = WireReport::read(r.data) {
                        say_wire(id.node, &w);
                    }
                }
                op::VOLT_ZERO => match r.data.first() {
                    Some(1) => say!("{}: ноль снят и записан во флеш", who),
                    _ => say!("{}: ноль снят, но во флеш не записан - после сброса снять заново", who),
                },
                op::ADDR => match r.data.first() {
                    Some(1) => say!("узел перешёл на адрес {}, записан во флеш", id.node),
                    _ => say!("узел перешёл на адрес {}, но во флеш не записан - после сброса прежний", id.node),
                },
                op::VOLT_SCOPE => say!("{}: снимок #{} снят, точки идут", who, r.data.first().copied().unwrap_or(0)),
                _ => say!("{} [{}]: {} ок", who, r.seq, op_name(r.op)),
            }
        }
        Class::Measure if kind_of(id.node) == node::VOLT => match id.channel {
            volt_ch::DC => {
                if let Ok(s) = VoltSample::read(data) {
                    say_volt(id.node, &s);
                }
            }
            volt_ch::WIRE => {
                if let Ok(w) = WireReport::read(data) {
                    say_wire(id.node, &w);
                }
            }
            volt_ch::SCOPE_HEAD => {
                if let Ok(h) = ScopeHead::read(data) {
                    SCOPE.lock(|s| {
                        let mut s = s.borrow_mut();
                        s.head = Some(h);
                        s.node = id.node;
                        s.got = 0;
                    });
                }
            }
            volt_ch::SCOPE_DATA => {
                if let Ok(c) = ScopeChunk::read(data) {
                    scope_chunk(id.node, &c);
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

fn kind_name(k: u8) -> &'static str {
    match k {
        node::MASTER => "мастер",
        node::VOLT => "вольтметр",
        node::CAN_GW => "CAN-шлюз",
        node::LIN_GW => "LIN-шлюз",
        _ => "узел ?",
    }
}

/// Имя узла для консоли: вид, и адрес - если он не по умолчанию.
struct Who(u8);

impl core::fmt::Display for Who {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let k = kind_of(self.0);
        f.write_str(kind_name(k))?;
        if k != self.0 { write!(f, " {}", self.0) } else { Ok(()) }
    }
}

fn uid_hex(l: &mut impl core::fmt::Write, uid: &[u8; 12]) {
    for b in uid {
        let _ = write!(l, "{:02x}", b);
    }
}

fn op_name(o: u8) -> &'static str {
    match o {
        op::PING => "ping",
        op::INFO => "info",
        op::LED => "led",
        op::RESET => "reset",
        op::SILENT => "silent",
        op::ADDR => "addr",
        op::VOLT_SCOPE => "scope",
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
    let kind = if i.kind != 0 { i.kind } else { i.node };
    let _ = write!(
        l,
        "{} (адрес {}), прошивка {}.{}.{}, протокол {}, uid ",
        kind_name(kind),
        i.node,
        i.fw[0],
        i.fw[1],
        i.fw[2],
        i.proto
    );
    uid_hex(&mut l, &i.uid);
    if i.flags & node_flag::ADDR_CONFLICT != 0 {
        let _ = write!(l, "  ДВОЙНИК НА АДРЕСЕ");
    }
    say(&l);
}

fn volts(mv: i32) -> f32 {
    mv as f32 / 1000.0
}

/// Подпись к измерению: только если вольтметр не на адресе по умолчанию.
fn tag(l: &mut Line, a: u8) {
    if a != node::VOLT {
        let _ = write!(l, "[{}] ", Who(a));
    }
}

fn say_volt(a: u8, s: &VoltSample) {
    let mut l = Line::new();
    tag(&mut l, a);
    let _ = write!(l, "U = {:.3} В  (опора {:.3} В, #{})", volts(s.mv), volts(s.vref_mv as i32), s.seq);
    if s.flags & volt_flag::OVER != 0 {
        let _ = write!(l, "  ВНЕ ДИАПАЗОНА");
    }
    if s.flags & volt_flag::NO_ZERO != 0 {
        let _ = write!(l, "  ноль не снят (zero)");
    }
    say(&l);
}

fn say_wire(a: u8, w: &WireReport) {
    let mut l = Line::new();
    tag(&mut l, a);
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

/// Кусок осциллограммы; последний - нарисовать.
fn scope_chunk(a: u8, c: &ScopeChunk) {
    let done = SCOPE.lock(|s| {
        let mut s = s.borrow_mut();
        let h = s.head?;
        if h.shot != c.shot || s.node != a {
            return None;
        }
        let first = c.first as usize;
        for (i, p) in c.points().enumerate() {
            if let Some(d) = s.data.get_mut(first + i) {
                *d = p;
            }
        }
        s.got += c.len();
        (s.got == h.count as usize).then_some(h)
    });
    if let Some(h) = done {
        SCOPE.lock(|s| plot(a, &h, &s.borrow().data[..h.count as usize]));
    }
}

const PLOT_W: usize = 64;
const PLOT_H: usize = 12;

/// Осциллограмма в консоль: огибающая (минимум..максимум по столбцу).
fn plot(a: u8, h: &ScopeHead, d: &[i16]) {
    let lo = d.iter().copied().min().unwrap_or(0) as i32;
    let hi = (d.iter().copied().max().unwrap_or(0) as i32).max(lo + 1);
    let unit = |v: i32| v as f32 * fcan::SCOPE_UNIT_MV as f32 / 1000.0;
    let dt_us = 1e9 / h.rate_mhz.max(1) as f32;
    let span_ms = dt_us * d.len() as f32 / 1000.0;

    let mut l = Line::new();
    tag(&mut l, a);
    let _ = write!(
        l,
        "осциллограмма #{}: {} точек через {:.2} мкс = {:.2} мс, {:.2}..{:.2} В",
        h.shot,
        d.len(),
        dt_us,
        span_ms,
        unit(lo),
        unit(hi)
    );
    if h.flags & scope_flag::TRIGGERED == 0 {
        let _ = write!(l, ", без синхронизации");
    }
    if h.flags & scope_flag::OVER != 0 {
        let _ = write!(l, " ВНЕ ДИАПАЗОНА");
    }
    say(&l);

    let w = PLOT_W.min(d.len());
    let mut cols = [(0usize, 0usize); PLOT_W];
    for (c, col) in cols.iter_mut().enumerate().take(w) {
        let part = &d[c * d.len() / w..((c + 1) * d.len() / w).max(c * d.len() / w + 1)];
        let mn = part.iter().copied().min().unwrap_or(0) as i32;
        let mx = part.iter().copied().max().unwrap_or(0) as i32;
        let row = |v: i32| ((hi - v) * (PLOT_H as i32 - 1) / (hi - lo)) as usize;
        *col = (row(mx), row(mn));
    }
    for r in 0..PLOT_H {
        let mut l = Line::new();
        let v = hi - (hi - lo) * r as i32 / (PLOT_H as i32 - 1);
        let _ = write!(l, "{:>7.2} |", unit(v));
        for &(top, bottom) in &cols[..w] {
            let _ = l.push(if (top..=bottom).contains(&r) { '#' } else { ' ' });
        }
        say(&l);
    }
    let mut l = Line::new();
    let _ = write!(l, "        +");
    let tc = h.trig as usize * w / d.len().max(1);
    for c in 0..w {
        let _ = l.push(if h.flags & scope_flag::TRIGGERED != 0 && c == tc { '^' } else { '-' });
    }
    let _ = write!(l, " {:.2} мс", span_ms);
    say(&l);
}

/// Точки последней осциллограммы числами, мВ, по 16 в строке. Ждём хост: точек
/// до 8192, это больше буфера консоли.
async fn scope_dump() {
    let Some(h) = SCOPE.lock(|s| s.borrow().head) else { return say("осциллограммы ещё не было - scope") };
    let n = h.count as usize;
    let got = SCOPE.lock(|s| s.borrow().got);
    if got < n {
        say!("осциллограмма #{} не дошла: {} из {} точек", h.shot, got, n);
    }
    say!("осциллограмма #{}: {} точек, {} мГц, фронт на {}, мВ:", h.shot, n, h.rate_mhz, h.trig);
    let mut i = 0;
    while i < n {
        let mut l = Line::new();
        let _ = write!(l, "{:>5}:", i);
        SCOPE.lock(|s| {
            for v in &s.borrow().data[i..(i + 16).min(n)] {
                let _ = write!(l, " {}", *v as i32 * fcan::SCOPE_UNIT_MV);
            }
        });
        let _ = l.push_str("\r\n");
        if embassy_time::with_timeout(embassy_time::Duration::from_secs(1), CONSOLE.write_all(l.as_bytes())).await.is_err() {
            return;
        }
        i += 16;
    }
}

/// `scope [fast|slow] [ШАГ] [ТОЧЕК]` | `scope dump`.
async fn scope_run<'a>(mut w: impl Iterator<Item = &'a str>) {
    let mut slow = true;
    let mut nums = [0u32; 2];
    let mut k = 0;
    for t in w.by_ref() {
        match t {
            "dump" => return scope_dump().await,
            "fast" => slow = false,
            "slow" => slow = true,
            _ => match t.parse() {
                Ok(v) if k < 2 => {
                    nums[k] = v;
                    k += 1;
                }
                _ => return say(SCOPE_HELP),
            },
        }
    }
    let win = fcan::SCOPE_WINDOW as u32;
    let step = if k > 0 { nums[0] } else { 1 };
    let count = if k > 1 { nums[1] } else { win / step.max(1) };
    if step == 0 || count == 0 || step * count > win {
        return say(SCOPE_HELP);
    }
    let mut a = [slow as u8, 0, 0, 0, 0];
    a[1..3].copy_from_slice(&(step as u16).to_le_bytes());
    a[3..5].copy_from_slice(&(count as u16).to_le_bytes());
    command(VOLT.load(Ordering::Relaxed), op::VOLT_SCOPE, &a).await;
}

const SCOPE_HELP: &str = "scope [fast|slow] [ШАГ] [ТОЧЕК] - ШАГ x ТОЧЕК до 8192; scope dump - числа";

/// `addr UID N`: узлу с этим номером кристалла - адрес N.
async fn addr_run<'a>(mut w: impl Iterator<Item = &'a str>) {
    let mut args = [0u8; 13];
    let ok = matches!(w.next().and_then(|u| unhex(u, &mut args[..12])), Some(12));
    match w.next().and_then(|n| n.parse::<u8>().ok()) {
        Some(n) if ok && node::assignable(n) => {
            args[12] = n;
            // всем: у двойников адрес общий, отзовётся только узел с этим uid
            command(node::BROADCAST, op::ADDR, &args).await;
        }
        _ => say("addr UID N - uid из nodes (24 hex), N = 2..15"),
    }
}

const HELP: &[&str] = &[
    "scan                 - поиск узлов",
    "nodes                - кто отвечал на поиск",
    "ping|info|reset N    - команда узлу с адресом N (2 - вольтметр)",
    "led N R G B          - цвет RGB узла (0 0 0 - вернуть узлу)",
    "boot N               - узел N в ПЗУ-загрузчик (прошивка по шине)",
    "volt N               - каким вольтметром командовать (сейчас - адрес 2)",
    "period MS            - вольтметр шлёт U раз в MS мс (0 - стоп)",
    "read | zero | wire   - вольтметр: замер, снять ноль, что за провод",
    "scope [fast|slow] [ШАГ] [ТОЧЕК] - осциллограмма; scope dump - числами",
    "addr UID N           - узлу с этим uid адрес N (два одинаковых узла)",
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
    match cmd {
        "bl" => return bl_run(w).await,
        "scope" => return scope_run(w).await,
        "addr" => return addr_run(w).await,
        _ => {}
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
            scan_send().await;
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
        "volt" => match addr(0).filter(|&n| node::assignable(n)) {
            Some(n) => {
                VOLT.store(n, Ordering::Relaxed);
                say!("команды вольтметра - на адрес {}", n);
            }
            None => say!("volt N - сейчас {}", VOLT.load(Ordering::Relaxed)),
        },
        "period" => match arg(0) {
            Some(ms) if ms <= u16::MAX as u32 => command(volt(), op::VOLT_PERIOD, &(ms as u16).to_le_bytes()).await,
            _ => say("period MS, 0..65535"),
        },
        "read" => command(volt(), op::VOLT_READ, &[]).await,
        "zero" => command(volt(), op::VOLT_ZERO, &[]).await,
        "wire" => command(volt(), op::VOLT_WIRE, &[]).await,
        _ => say("неизвестная команда, help"),
    }
}

fn volt() -> u8 {
    VOLT.load(Ordering::Relaxed)
}

type BlLine = String<600>;

/// Начало флеша узла - отсюда стартует прошивка.
const FLASH_START: u32 = 0x0800_0000;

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

/// Поиск с чистого листа: таблица узлов и отметки двойников - заново.
async fn scan_send() {
    NODES.lock(|t| *t.borrow_mut() = [None; 16]);
    TWINS.lock(|c| c.set(0));
    send(Id::new(Class::Discover, node::BROADCAST, 0), &[]).await;
}

/// Узлы, известные по поиску (бит на адрес).
fn known_nodes() -> u16 {
    NODES.lock(|t| t.borrow().iter().enumerate().filter(|(_, e)| e.is_some()).fold(0, |m, (i, _)| m | 1 << i))
}

/// Всем узлам: молчать `s` секунд (0 - снова говорить). Пока узел в
/// ПЗУ-загрузчике, чужой кадр на шине тот принял бы за команду. Кадр с адресом 0
/// (0x080) - не из кодов загрузчика, загрузчику его не шлём: только до `start`
/// и после `go`/`stop`. Возвращает известные по поиску узлы, которые не
/// подтвердили (бит на адрес): старая прошивка без SILENT, узел завис.
async fn quiet(s: u16) -> u16 {
    SILENT_ACK.lock(|c| c.set(0));
    command(node::BROADCAST, op::SILENT, &s.to_le_bytes()).await;
    // ответы узлов - до того, как шина отойдёт загрузчику
    embassy_time::Timer::after_millis(100).await;
    known_nodes() & !SILENT_ACK.lock(|c| c.get())
}

/// Перед прошивкой узла `n` (0 - узел уже в загрузчике): свежий поиск, на
/// адресе один узел, все известные узлы замолчали. `Err` - строка `bl err`.
/// `Ok` - номер кристалла, которого ждём в загрузчике.
async fn bl_precheck(n: u8) -> Result<Option<[u8; 12]>, BlLine> {
    let mut e = BlLine::new();
    let mut expect = None;
    if n != 0 {
        scan_send().await;
        // ответы на поиск - до 93 мс (fcan::discover_slot)
        embassy_time::Timer::after_millis(150).await;
        if TWINS.lock(|c| c.get()) & 1 << n != 0 {
            let _ = write!(e, "на адресе {} два узла - сначала развести (addr UID N), иначе в загрузчик уйдут оба", n);
            return Err(e);
        }
        match NODES.lock(|t| t.borrow()[n as usize]) {
            Some(i) => expect = Some(i.uid),
            None => {
                let _ = write!(e, "узел {} не ответил на поиск", n);
                return Err(e);
            }
        }
    }
    let missing = quiet(bl::SILENT_S).await;
    if missing != 0 {
        quiet(0).await;
        let _ = write!(e, "не замолчали (SILENT) -");
        for a in (0..16u8).filter(|a| missing & 1 << a != 0) {
            let _ = write!(e, " {} (адрес {})", Who(a), a);
        }
        let _ = write!(e, "; старая прошивка? загрузчик принял бы их кадры за команды");
        return Err(e);
    }
    Ok(expect)
}

async fn bl_run<'a>(mut w: impl Iterator<Item = &'a str>) {
    let sub = w.next().unwrap_or("");
    let a1 = w.next();
    let a2 = w.next();
    let mut t = BlLine::new();
    let r = match sub {
        "start" => match dec_u32(a1).filter(|&n| n < 16) {
            Some(n) => {
                let n = n as u8;
                bl::stop();
                let expect = match bl_precheck(n).await {
                    Ok(u) => u,
                    Err(e) => {
                        let _ = CONSOLE.try_write(b"bl err ");
                        return say(&e);
                    }
                };
                let booted = n == 0 || bl::boot(n).await;
                let r = async {
                    let v = bl::sync().await?;
                    let pid = bl::get_id().await?;
                    let _ = write!(t, "загрузчик v{}.{}, кристалл {:03x}", v >> 4, v & 0x0f, pid);
                    if !booted {
                        let _ = write!(t, " (узел не подтвердил BOOT - был уже в загрузчике?)");
                    }
                    Ok::<_, bl::Error>(bl::read_uid().await)
                }
                .await;
                match r {
                    Err(e) => Err(e),
                    Ok(uid) => match (expect, uid) {
                        (Some(want), Ok(got)) if got != want => {
                            // не тот узел - ничего не стираем, отпускаем его в его прошивку
                            let _ = bl::go(FLASH_START).await;
                            quiet(0).await;
                            let mut e = BlLine::new();
                            let _ = write!(e, "bl err в загрузчике не тот узел: uid ");
                            uid_hex(&mut e, &got);
                            let _ = write!(e, ", а на адресе {} отвечал ", n);
                            uid_hex(&mut e, &want);
                            let _ = write!(e, " - отпущен, ничего не стёрто");
                            return say(&e);
                        }
                        (Some(_), Ok(_)) => {
                            let _ = write!(t, ", uid сверен");
                            bl::READY.store(true, Ordering::Relaxed);
                            Ok(t)
                        }
                        (Some(_), Err(_)) => {
                            // загрузчик не дал прочитать область uid - остаётся адресный BOOT
                            let _ = write!(t, ", uid не прочитать - не сверен");
                            bl::READY.store(true, Ordering::Relaxed);
                            Ok(t)
                        }
                        (None, uid) => {
                            if let Ok(u) = uid {
                                let _ = write!(t, ", uid ");
                                uid_hex(&mut t, &u);
                            }
                            bl::READY.store(true, Ordering::Relaxed);
                            Ok(t)
                        }
                    },
                }
            }
            None => return say("bl start N"),
        },
        "erase" | "w" if !bl::READY.load(Ordering::Relaxed) => return say("bl err сначала bl start N"),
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
            let r = bl::go(hex_u32(a1).unwrap_or(FLASH_START)).await;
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
