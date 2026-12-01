//! Клиент ПЗУ-загрузчика STM32 по FDCAN - прошивка узла по шине.
//!
//! Протокол сверен по исходникам ST OpenBootloader (stm32-mw-openbl,
//! Modules/FDCAN/openbl_fdcan_cmd.c); описание - AN5405. Сам документ с st.com
//! скачать не удалось, поэтому места, где ПЗУ может вести себя иначе, чем
//! OpenBootloader, обойдены (см. `erase`).
//!
//! - Шина та же: 250 кбит/с + 1 Мбит/с, FD с BRS, 11-битный идентификатор.
//! - Идентификатор кадра - код команды; загрузчик отвечает тем же
//!   идентификатором. ACK - один байт `0x79`, NACK - `0x1F`.
//! - Адрес - 4 байта, старший первым; длина - один байт «N - 1», до 256 байт.
//! - Данные идут кадрами по 64 байта.
//! - Первый же кадр на шине загрузчик считает выбором интерфейса и разбирает
//!   как команду. Поэтому, пока узел в загрузчике, на шине должно быть тихо:
//!   перед `start` мастер шлёт всем узлам SILENT, после `go`/`stop` - отбой.

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer, with_timeout};

const GET: u8 = 0x00;
const GET_ID: u8 = 0x02;
const READ: u8 = 0x11;
const GO: u8 = 0x21;
const WRITE: u8 = 0x31;
const ERASE: u8 = 0x44;

const ACK: u8 = 0x79;
const NACK: u8 = 0x1F;

/// Страниц в одной команде стирания: список - один кадр 64 байта по 2 байта на
/// страницу, и место ещё на одну, если ПЗУ считает число страниц как «N - 1».
const PAGES_PER_ERASE: usize = 31;

/// На сколько глушить узлы, с: срок - на случай, если мастер не вернётся
/// (выдернули USB посреди прошивки); прошивка вольтметра идёт секунды.
pub const SILENT_S: u16 = 300;

/// Уникальный номер кристалла G0B1 (RM0444, 96 бит) - тот же, что узел шлёт в
/// `NodeInfo` (embassy читает его отсюда же, байт за байтом).
const UID_ADDR: u32 = 0x1FFF_7590;

/// Пока поднят - кадры с идентификатором до 0xFF идут сюда, а не в разбор `fcan`.
pub static ACTIVE: AtomicBool = AtomicBool::new(false);
/// `bl start` прошёл все проверки - можно стирать и писать.
pub static READY: AtomicBool = AtomicBool::new(false);
/// Узел подтвердил уход в загрузчик (класс 14, канал 1) - адрес узла.
pub static BOOTED: Signal<CriticalSectionRawMutex, u8> = Signal::new();

pub struct Raw {
    pub id: u16,
    pub len: u8,
    pub data: [u8; 64],
}

static RX: Channel<CriticalSectionRawMutex, Raw, 16> = Channel::new();

/// Из приёма шины: кадр загрузчика.
pub fn push(id: u16, data: &[u8]) {
    let mut r = Raw { id, len: data.len() as u8, data: [0; 64] };
    r.data[..data.len()].copy_from_slice(data);
    let _ = RX.try_send(r);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Загрузчик не ответил вовремя.
    Timeout,
    /// Загрузчик отказал (NACK): адрес вне памяти, защита от чтения, ...
    Nack,
    /// Ответ не по протоколу.
    Proto,
    /// Прочитанное после записи не совпало с записанным.
    Verify,
}

impl Error {
    pub fn text(self) -> &'static str {
        match self {
            Error::Timeout => "нет ответа",
            Error::Nack => "загрузчик отказал (NACK)",
            Error::Proto => "ответ не по протоколу",
            Error::Verify => "прочитано не то, что записано",
        }
    }
}

async fn tx(id: u8, data: &[u8]) {
    crate::send_raw(id as u16, data).await;
}

async fn frame(id: u8, ms: u64) -> Result<Raw, Error> {
    let deadline = embassy_time::Instant::now() + Duration::from_millis(ms);
    loop {
        let left = deadline.saturating_duration_since(embassy_time::Instant::now());
        let r = with_timeout(left, RX.receive()).await.map_err(|_| Error::Timeout)?;
        if r.id == id as u16 {
            return Ok(r);
        }
    }
}

async fn ack(id: u8, ms: u64) -> Result<(), Error> {
    let r = frame(id, ms).await?;
    match (r.len, r.data[0]) {
        (1.., ACK) => Ok(()),
        (1.., NACK) => Err(Error::Nack),
        _ => Err(Error::Proto),
    }
}

/// Хвосты прошлых обменов (повторы `sync`, лишние ACK) - выбросить.
fn drain() {
    while RX.try_receive().is_ok() {}
}

fn addr_be(addr: u32) -> [u8; 4] {
    addr.to_be_bytes()
}

/// Узел - в загрузчик: команда BOOT и ожидание подтверждения.
/// `false` - узел не подтвердил (может быть, он уже в загрузчике: чистый кристалл).
pub async fn boot(node: u8) -> bool {
    BOOTED.reset();
    crate::send(fcan::Id::new(fcan::Class::Boot, node, 0), &fcan::BOOT_MAGIC).await;
    let ok = with_timeout(Duration::from_millis(500), BOOTED.wait()).await == Ok(node);
    // сброс узла и запуск загрузчика
    Timer::after_millis(200).await;
    ok
}

/// Первый кадр - Get: выбирает FDCAN в загрузчике и заодно проверяет связь.
/// Возвращает версию протокола загрузчика.
pub async fn sync() -> Result<u8, Error> {
    ACTIVE.store(true, Ordering::Relaxed);
    let mut last = Error::Timeout;
    for _ in 0..10 {
        drain();
        tx(GET, &[]).await;
        match ack(GET, 150).await {
            Ok(()) => {
                let n = frame(GET, 200).await?.data[0];
                let version = frame(GET, 200).await?.data[0];
                for _ in 0..n {
                    frame(GET, 200).await?;
                }
                ack(GET, 200).await?;
                return Ok(version);
            }
            Err(Error::Timeout) => last = Error::Timeout,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// Номер кристалла (PID): у STM32G0B1 - 0x467.
pub async fn get_id() -> Result<u16, Error> {
    drain();
    tx(GET_ID, &[]).await;
    ack(GET_ID, 200).await?;
    let f = frame(GET_ID, 200).await?;
    ack(GET_ID, 200).await?;
    Ok(u16::from_be_bytes([f.data[0], f.data[1]]))
}

/// Стереть `count` страниц флеша с номера `first`.
///
/// Неясно, как ПЗУ считает число страниц - «N» (так в OpenBootloader) или
/// «N - 1» (как у Extended Erase по USART). Поэтому список дополняется
/// последней страницей: при любом счёте стирается ровно нужное (последняя -
/// возможно, дважды). Второй ACK перед списком у OpenBootloader есть, у ПЗУ
/// может не быть - его ждём недолго и идём дальше.
pub async fn erase(first: u16, count: u16) -> Result<(), Error> {
    let mut page = first;
    let end = first + count;
    while page < end {
        let k = ((end - page) as usize).min(PAGES_PER_ERASE);
        drain();
        tx(ERASE, &(k as u16).to_be_bytes()).await;
        ack(ERASE, 500).await?;
        match ack(ERASE, 100).await {
            Ok(()) | Err(Error::Timeout) => {}
            Err(e) => return Err(e),
        }
        let mut list = [0u8; 64];
        for i in 0..32 {
            let p = page + i.min(k - 1) as u16;
            list[2 * i..2 * i + 2].copy_from_slice(&p.to_be_bytes());
        }
        tx(ERASE, &list).await;
        // страница G0 стирается до ~40 мс
        ack(ERASE, 500 + 60 * k as u64).await?;
        page += k as u16;
    }
    Ok(())
}

/// Записать до 256 байт. Флеш G0 пишется двойными словами - адрес кратен 8,
/// хвост дополняется 0xFF.
pub async fn write(addr: u32, data: &[u8]) -> Result<(), Error> {
    if data.is_empty() || data.len() > 256 || addr % 8 != 0 {
        return Err(Error::Proto);
    }
    let n = data.len().next_multiple_of(8);
    let mut a = [0u8; 5];
    a[..4].copy_from_slice(&addr_be(addr));
    a[4] = (n - 1) as u8;
    drain();
    tx(WRITE, &a).await;
    ack(WRITE, 500).await?;
    let mut off = 0;
    while off < n {
        let mut f = [0xFFu8; 64];
        let take = data.len().saturating_sub(off).min(64);
        f[..take].copy_from_slice(&data[off..off + take]);
        tx(WRITE, &f).await;
        off += 64;
    }
    ack(WRITE, 1000).await
}

/// Прочитать до 256 байт.
pub async fn read(addr: u32, out: &mut [u8]) -> Result<(), Error> {
    if out.is_empty() || out.len() > 256 {
        return Err(Error::Proto);
    }
    let mut a = [0u8; 5];
    a[..4].copy_from_slice(&addr_be(addr));
    a[4] = (out.len() - 1) as u8;
    drain();
    tx(READ, &a).await;
    ack(READ, 500).await?;
    for chunk in out.chunks_mut(64) {
        let f = frame(READ, 200).await?;
        chunk.copy_from_slice(&f.data[..chunk.len()]);
    }
    ack(READ, 200).await
}

/// Номер кристалла узла в загрузчике - сверить, тот ли это узел.
/// Область uid вне флеша; если ПЗУ её читать не даёт - `Nack`.
pub async fn read_uid() -> Result<[u8; 12], Error> {
    let mut u = [0u8; 12];
    read(UID_ADDR, &mut u).await?;
    Ok(u)
}

/// Записать и прочитать обратно.
pub async fn write_verify(addr: u32, data: &[u8]) -> Result<(), Error> {
    write(addr, data).await?;
    let mut back = [0u8; 256];
    read(addr, &mut back[..data.len()]).await?;
    if back[..data.len()] == *data { Ok(()) } else { Err(Error::Verify) }
}

/// Запустить прошивку с адреса (начало флеша - 0x08000000). Узел уходит с
/// загрузчика, кадры снова разбираются как `fcan`.
pub async fn go(addr: u32) -> Result<(), Error> {
    drain();
    tx(GO, &addr_be(addr)).await;
    let r = async {
        ack(GO, 500).await?;
        ack(GO, 500).await
    }
    .await;
    ACTIVE.store(false, Ordering::Relaxed);
    READY.store(false, Ordering::Relaxed);
    r
}

pub fn stop() {
    ACTIVE.store(false, Ordering::Relaxed);
    READY.store(false, Ordering::Relaxed);
    drain();
}
