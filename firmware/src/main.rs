#![no_std]
#![no_main]
#![deny(
  clippy::mem_forget,
  reason = "mem::forget is generally not safe to do with esp_hal types holding buffers."
)]

use esp_backtrace as _;
use esp_hal::{
  Blocking,
  clock::CpuClock,
  delay::Delay,
  gpio::{DriveStrength, Input, InputConfig, InputPin, Level, Output, OutputConfig, Pull},
  i2c::master::{Config as I2cConfig, I2c},
  main,
  rmt::Rmt,
  time::{Duration, Instant, Rate},
  timer::timg::{MwdtStage, TimerGroup},
  usb_serial_jtag::UsbSerialJtag,
};
use esp_hal_smartled::{SmartLedsAdapter, smart_led_buffer};
use smart_leds::{RGB8, SmartLedsWrite, brightness};

// App descriptor required by esp-idf bootloader
esp_bootloader_esp_idf::esp_app_desc!();

const BRIGHTNESS: u8 = 25; // 0..255 (25 ist gut sichtbar, blendet aber nicht)
const DEBOUNCE: Duration = Duration::from_millis(20); // so lange stabil Low, bis Druck zählt

const OLED_ADDR: u8 = 0x3C;
const OLED_INIT: [u8; 26] = [
  0x00, 0xAE, 0xD5, 0x80, 0xA8, 0x3F, 0xD3, 0x00, 0x40, 0x8D, 0x14, 0x20, 0x02, 0xA1, 0xC8, 0xDA,
  0x12, 0x81, 0xCF, 0xD9, 0xF1, 0xDB, 0x40, 0xA4, 0xA6, 0xAF,
];

// Paket nach 'F': Breite Titel, Breite Artist (je u16 LE), Cover, Titel, Artist (SSD1306-Pages)
const HEADER: usize = 4;
const COVER: usize = 64 * 8;
const MAX_WIDTH: usize = 1024;
const TITLE_PAGES: usize = 3;
const ARTIST_PAGES: usize = 2;
const MAX_PACKET: usize = HEADER + COVER + MAX_WIDTH * (TITLE_PAGES + ARTIST_PAGES);
const HOST_TIMEOUT: Duration = Duration::from_secs(10); // Daemon meldet sich alle 2 s
const RX_TIMEOUT: Duration = Duration::from_millis(200);

const TEXT_X: usize = 66;
const TEXT_WIDTH: usize = 128 - TEXT_X;
const SCROLL_GAP: usize = 24;
const SCROLL_PAUSE_MS: u64 = 2000;
const SCROLL_STEP_MS: u64 = 33; // 1 px pro Schritt, ca. 30 px/s

// 12x16 px, Bit 11 = linke Spalte
const MIC_ICON: [u16; 16] = [
  0b000011110000,
  0b000111111000,
  0b000111111000,
  0b000111111000,
  0b000111111000,
  0b000111111000,
  0b010111111010,
  0b010111111010,
  0b010111111010,
  0b010011110010,
  0b001000000100,
  0b000111111000,
  0b000001100000,
  0b000001100000,
  0b000111111000,
  0b000000000000,
];

static mut PACKET: [u8; MAX_PACKET] = [0; MAX_PACKET];
static mut FRAME: [u8; 1024] = [0; 1024];

type Usb = UsbSerialJtag<'static, Blocking>;

/// Externe RGB-LED (gemeinsame Kathode): je Farbe nur an oder aus.
fn set_rgb(pins: &mut [Output<'_>; 3], color: RGB8) {
  for (pin, value) in pins.iter_mut().zip([color.r, color.g, color.b]) {
    pin.set_level(if value > 0 { Level::High } else { Level::Low });
  }
}

struct Button {
  input: Input<'static>,
  command: u8,
  low_since: Option<Instant>,
  sent: bool,
}

impl Button {
  /// Taster gegen GND mit internem Pull-up (gedrückt = Low).
  fn new(pin: impl InputPin + 'static, command: u8) -> Self {
    let input = Input::new(pin, InputConfig::default().with_pull(Pull::Up));
    Self {
      input,
      command,
      low_since: None,
      sent: false,
    }
  }

  /// Entprellt: je Druck genau einmal true, sobald der Pin DEBOUNCE lang Low ist.
  fn pressed(&mut self) -> bool {
    if self.input.is_high() {
      self.low_since = None;
      self.sent = false;
      return false;
    }
    let since = *self.low_since.get_or_insert_with(Instant::now);
    let pressed = !self.sent && since.elapsed() >= DEBOUNCE;
    self.sent |= pressed;
    pressed
  }
}

/// Füllt `buf`; false, wenn 200 ms lang keine Daten kommen.
fn read_exact(usb: &mut Usb, buf: &mut [u8]) -> bool {
  let mut last = Instant::now();
  for slot in buf {
    *slot = loop {
      if let Ok(byte) = usb.read_byte() {
        last = Instant::now();
        break byte;
      }
      if last.elapsed() > RX_TIMEOUT {
        return false;
      }
    };
  }
  true
}

/// Liest ein Musikpaket und liefert die Breiten von Titel und Artist.
fn read_song(usb: &mut Usb, packet: &mut [u8; MAX_PACKET]) -> Option<(usize, usize)> {
  if !read_exact(usb, &mut packet[..HEADER]) {
    return None;
  }
  let title = usize::from(u16::from_le_bytes([packet[0], packet[1]]));
  let artist = usize::from(u16::from_le_bytes([packet[2], packet[3]]));
  if !(1..=MAX_WIDTH).contains(&title) || !(1..=MAX_WIDTH).contains(&artist) {
    return None;
  }
  let len = HEADER + COVER + title * TITLE_PAGES + artist * ARTIST_PAGES;
  read_exact(usb, &mut packet[HEADER..len]).then_some((title, artist))
}

fn draw_text(frame: &mut [u8; 1024], strip: &[u8], width: usize, first_page: usize, step: usize) {
  let period = width + SCROLL_GAP;
  let offset = if width > TEXT_WIDTH { step % period } else { 0 };
  for (page, row) in strip.chunks_exact(width).enumerate() {
    for x in 0..TEXT_WIDTH {
      let pos = x + offset;
      let pos = if width > TEXT_WIDTH {
        pos % period
      } else {
        pos
      };
      frame[(first_page + page) * 128 + TEXT_X + x] = row.get(pos).copied().unwrap_or(0);
    }
  }
}

fn draw_mic(frame: &mut [u8; 1024], muted: bool, left: usize, top: usize, scale: usize) {
  for y in 0..16 * scale {
    for x in 0..12 * scale {
      let (col, row) = (x / scale, y / scale);
      let mut on = MIC_ICON[row] >> (11 - col) & 1 == 1;
      if muted {
        // Diagonaler Strich mit dunklem Rand
        match row as i32 - col as i32 - 2 {
          0 | 1 => on = true,
          -1 | 2 => on = false,
          _ => {}
        }
      }
      if on {
        let (px, py) = (left + x, top + y);
        frame[py / 8 * 128 + px] |= 1 << (py % 8);
      }
    }
  }
}

/// Überträgt einen Ausschnitt. Fehler ignorieren: LED und Taster laufen auch ohne OLED.
fn flush(
  i2c: &mut I2c<'_, Blocking>,
  frame: &[u8; 1024],
  pages: core::ops::Range<usize>,
  x: usize,
) {
  for page in pages {
    let address = [
      0x00,
      0xB0 | page as u8,
      (x & 0x0F) as u8,
      0x10 | (x >> 4) as u8,
    ];
    if i2c.write(OLED_ADDR, &address).is_err() {
      return;
    }
    for chunk in frame[page * 128 + x..(page + 1) * 128].chunks(31) {
      let mut data = [0x40; 32];
      data[1..=chunk.len()].copy_from_slice(chunk);
      if i2c.write(OLED_ADDR, &data[..=chunk.len()]).is_err() {
        return;
      }
    }
  }
}

#[main]
fn main() -> ! {
  let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
  let peripherals = esp_hal::init(config);

  // Main Watchdog Timer (MWDT) setup
  let timg0 = TimerGroup::new(peripherals.TIMG0);
  let mut wdt0 = timg0.wdt;
  wdt0.enable();
  wdt0.set_timeout(MwdtStage::Stage0, Duration::from_secs(30));

  let delay = Delay::new();

  // RMT für WS2812 auf GPIO 8 initialisieren (80 MHz Takt)
  let rmt = Rmt::new(peripherals.RMT, Rate::from_mhz(80)).expect("Failed to initialize RMT");
  let mut rmt_buffer = smart_led_buffer!(1);
  let mut led = SmartLedsAdapter::new(rmt.channel0, peripherals.GPIO8, &mut rmt_buffer);

  // USB-Serial-JTAG Schnittstelle initialisieren
  let mut usb_serial = UsbSerialJtag::new(peripherals.USB_DEVICE);

  // Taster jeweils zwischen GPIO und GND
  let mut buttons = [
    Button::new(peripherals.GPIO19, b'T'), // Mikrofon stumm/aktiv
    Button::new(peripherals.GPIO20, b'<'), // Vorheriger Titel
    Button::new(peripherals.GPIO0, b'P'),  // Play/Pause
    Button::new(peripherals.GPIO1, b'>'),  // Nächster Titel
  ];

  // OLED an GPIO 6 (SDA) und GPIO 7 (SCL)
  let mut i2c = I2c::new(
    peripherals.I2C0,
    I2cConfig::default().with_frequency(Rate::from_khz(400)),
  )
  .expect("Failed to initialize I2C")
  .with_sda(peripherals.GPIO6)
  .with_scl(peripherals.GPIO7);
  delay.delay_millis(100); // OLED braucht nach dem Einschalten etwas Zeit
  let _ = i2c.write(OLED_ADDR, &OLED_INIT);

  // SAFETY: main läuft genau einmal, das sind die einzigen Referenzen
  let packet = unsafe { &mut *(&raw mut PACKET) };
  let frame = unsafe { &mut *(&raw mut FRAME) };
  let mut song: Option<(usize, usize)> = None;
  let mut song_start = Instant::now();
  let mut muted: Option<bool> = None;
  let mut redraw = true;
  let mut last_step = 0;

  // Hinweis: Manche C6 Super Mini Boards nutzen RGB statt GRB.
  // Falls Rot und Grün vertauscht sind, einfach die ersten zwei Werte in RGB8::new() tauschen.
  let color_wait = RGB8::new(0, 0, 255); // Blau: Wartet auf Host
  let color_muted = RGB8::new(255, 0, 0); // Rot: Mikrofon Muted
  let color_unmuted = RGB8::new(0, 255, 0); // Grün: Mikrofon Aktiv
  let color_off = RGB8::new(0, 0, 0);

  // Externe RGB-LED, Reihenfolge Rot, Grün, Blau
  let rgb_config = OutputConfig::default().with_drive_strength(DriveStrength::_5mA);
  let mut rgb = [
    Output::new(peripherals.GPIO3, Level::Low, rgb_config),
    Output::new(peripherals.GPIO2, Level::Low, rgb_config),
    Output::new(peripherals.GPIO18, Level::Low, rgb_config),
  ];
  let mut color = color_wait;
  let mut shown_color = None;

  // Ohne Lebenszeichen vom Host (PC aus oder im Standby) LEDs und OLED abschalten
  let mut last_rx = Instant::now();
  let mut asleep = false;

  // 'R' (Ready): Host soll Mic-Status und Musik (erneut) senden
  let _ = usb_serial.write_byte_nb(b'R');
  let _ = usb_serial.flush_tx_nb();

  loop {
    // Feed watchdog timer regularly
    wdt0.feed();

    while let Ok(byte) = usb_serial.read_byte() {
      last_rx = Instant::now();
      match byte {
        b'M' | b'U' => {
          let new = Some(byte == b'M');
          redraw |= muted != new;
          muted = new;
        }
        b'F' => {
          song = read_song(&mut usb_serial, packet);
          song_start = Instant::now();
          last_step = 0;
          redraw = true;
        }
        b'I' => {
          redraw |= song.is_some();
          song = None;
        }
        _ => {}
      }

      color = match byte {
        b'M' => color_muted,
        b'U' => color_unmuted,
        b'O' => color_off,
        _ => color,
      };
    }

    let host_gone = last_rx.elapsed() > HOST_TIMEOUT;
    if host_gone != asleep {
      asleep = host_gone;
      let power = if asleep { 0xAE } else { 0xAF }; // Display aus/an, Bildinhalt bleibt erhalten
      let _ = i2c.write(OLED_ADDR, &[0x00, power]);
    }

    let target_color = if asleep { color_off } else { color };
    if shown_color != Some(target_color) {
      shown_color = Some(target_color);
      let _ = led.write(brightness([target_color].into_iter(), BRIGHTNESS));
      set_rgb(&mut rgb, target_color);
    }

    for button in &mut buttons {
      // Ohne Host nicht senden: der Druck käme sonst erst nach dem nächsten PC-Start an
      if button.pressed() && !asleep {
        // Fehler ignorieren: ohne verbundenen Host läuft der TX-Puffer voll
        let _ = usb_serial.write_byte_nb(button.command);
        let _ = usb_serial.flush_tx_nb();
      }
    }

    let step = (song_start
      .elapsed()
      .as_millis()
      .saturating_sub(SCROLL_PAUSE_MS)
      / SCROLL_STEP_MS) as usize;
    let scrolling = song.is_some_and(|(title, artist)| title.max(artist) > TEXT_WIDTH);
    if !asleep && (redraw || (scrolling && step != last_step)) {
      last_step = step;
      if redraw {
        frame.fill(0);
      }
      if let Some((title, artist)) = song {
        let (cover, text) = packet[HEADER..].split_at(COVER);
        let (title_strip, rest) = text.split_at(title * TITLE_PAGES);
        draw_text(frame, title_strip, title, 0, step);
        draw_text(
          frame,
          &rest[..artist * ARTIST_PAGES],
          artist,
          TITLE_PAGES,
          step,
        );
        if redraw {
          for (page, row) in cover.chunks_exact(64).enumerate() {
            frame[page * 128..page * 128 + 64].copy_from_slice(row);
          }
        }
      }
      if redraw {
        if let Some(muted) = muted {
          let (left, top, scale) = if song.is_some() {
            (116, 48, 1)
          } else {
            (46, 8, 3)
          };
          draw_mic(frame, muted, left, top, scale);
        }
        flush(&mut i2c, frame, 0..8, 0);
      } else {
        flush(&mut i2c, frame, 0..TITLE_PAGES + ARTIST_PAGES, TEXT_X);
      }
      redraw = false;
    }

    delay.delay_millis(5);
  }
}
