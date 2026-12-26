//! Laufenden MPRIS-Song abfragen und als 1-Bit-Paket für das OLED rendern.

use std::{
  env,
  error::Error,
  fs,
  io::Write,
  path::PathBuf,
  process::{Command, Stdio},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const IDLE: &[u8] = b"I";
const MAX_WIDTH: usize = 1024; // muss zu MAX_WIDTH in der Firmware passen
const MAX_COVER_BYTES: u64 = 5_000_000;
// \x1e/\x1f als Trenner, weil Titel Zeilenumbrüche enthalten können
const FORMAT: &str = "\x1e{{status}}\x1f{{title}}\x1f{{artist}}\x1f{{mpris:artUrl}}\x1f{{playerName}}\x1f{{playerInstance}}\x1f";
// MPRIS-Namen von Browsern: nur anzeigen, wenn kein anderer Player spielt.
// shortcut: spielen mehrere Musik-Apps, gewinnt die erste von playerctl; bei Bedarf Startzeit merken
const BROWSERS: [&str; 8] = [
  "chromium",
  "chrome",
  "google-chrome",
  "brave",
  "firefox",
  "vivaldi",
  "opera",
  "edge",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Song {
  title: String,
  artist: String,
  art_url: String,
}

struct Player {
  status: String,
  song: Song,
  is_browser: bool,
  instance: String,
}

fn bin(var: &str, default: &str) -> String {
  env::var(var).unwrap_or_else(|_| default.to_string())
}

/// Meldet jede Änderung an einem Player mit mindestens einer Ausgabezeile.
pub fn follow_command() -> Command {
  let mut command = Command::new(bin("PLAYERCTL_BIN", "playerctl"));
  command.args(["-a", "-F", "metadata", "--format", FORMAT]);
  command
}

fn query_players() -> Vec<Player> {
  Command::new(bin("PLAYERCTL_BIN", "playerctl"))
    .args(["-a", "metadata", "--format", FORMAT])
    .stderr(Stdio::null())
    .output()
    .map(|output| parse_players(&String::from_utf8_lossy(&output.stdout)))
    .unwrap_or_default()
}

fn parse_players(output: &str) -> Vec<Player> {
  let parse = |record: &str| {
    let mut fields = record.split('\x1f');
    let player = Player {
      status: fields.next()?.to_string(),
      song: Song {
        title: clean(fields.next()?),
        artist: clean(fields.next()?),
        art_url: fields.next()?.to_string(),
      },
      is_browser: BROWSERS.contains(&fields.next()?),
      instance: fields.next()?.to_string(),
    };
    (!player.song.title.is_empty()).then_some(player)
  };
  output.split('\x1e').filter_map(parse).collect()
}

pub fn current_song() -> Option<Song> {
  playing(query_players())
}

fn playing(players: Vec<Player>) -> Option<Song> {
  // min_by_key nimmt bei Gleichstand den ersten
  let shown = players
    .into_iter()
    .filter(|player| player.status == "Playing")
    .min_by_key(|player| player.is_browser)?;
  Some(shown.song)
}

/// Führt einen playerctl-Befehl aus. `last` merkt sich den zuletzt per Taster gesteuerten Player.
pub fn control(action: &str, last: &mut String) {
  let Some(instance) = control_target(query_players(), last) else {
    return;
  };
  let _ = Command::new(bin("PLAYERCTL_BIN", "playerctl"))
    .args(["-p", &instance, action])
    .status();
  *last = instance;
}

/// Zuerst der zuletzt gesteuerte, wenn er pausiert ist: Sonst würde der zweite Druck auf
/// Play/Pause ein nebenher laufendes Video anhalten. Dann der angezeigte, dann ein pausierter.
fn control_target(players: Vec<Player>, last: &str) -> Option<String> {
  let rank = |player: &Player| match player.status.as_str() {
    "Paused" if player.instance == last => Some(0),
    "Playing" => Some(1),
    "Paused" => Some(2),
    _ => None,
  };
  let (_, target) = players
    .into_iter()
    .filter_map(|player| Some(((rank(&player)?, player.is_browser), player)))
    .min_by_key(|(key, _)| *key)?;
  Some(target.instance)
}

/// Eine Zeile ohne Steuerzeichen; mehr als 300 Zeichen passen ohnehin nicht in MAX_WIDTH.
fn clean(text: &str) -> String {
  let text: String = text
    .chars()
    .map(|c| if c.is_control() { ' ' } else { c })
    .take(300)
    .collect();
  text.trim().to_string()
}

pub fn render(song: &Song) -> Result<Vec<u8>> {
  let title = render_text(&song.title, "Noto Sans 16px", 24)?;
  let artist = render_text(&song.artist, "Noto Sans 11px", 16)?;
  let cover = match load_cover(&song.art_url).and_then(|data| render_cover(&data)) {
    Ok(cover) => cover,
    Err(e) => {
      eprintln!("Kein Cover: {e}");
      magick(
        &[
          "-size", "64x64", "xc:white", "-fill", "black", "-draw", NOTE,
        ],
        &[],
      )?
    }
  };
  packet(&cover, &title, &artist)
}

const NOTE: &str = "ellipse 22,46 8,6 0,360 ellipse 44,42 8,6 0,360 \
  rectangle 27,16 30,46 rectangle 49,12 52,42 polygon 27,16 52,12 52,20 27,24";

fn packet(cover: &Bitmap, title: &Bitmap, artist: &Bitmap) -> Result<Vec<u8>> {
  if (cover.width, cover.height, title.height, artist.height) != (64, 64, 24, 16) {
    return Err("unerwartete Bildgröße".into());
  }
  let mut out = vec![b'F'];
  for strip in [title, artist] {
    if !(1..=MAX_WIDTH).contains(&strip.width) {
      return Err("unerwartete Textbreite".into());
    }
    out.extend((strip.width as u16).to_le_bytes());
  }
  for bitmap in [cover, title, artist] {
    out.extend(bitmap.pages());
  }
  Ok(out)
}

fn render_text(text: &str, font: &str, height: usize) -> Result<Bitmap> {
  let dir = env::var_os("XDG_RUNTIME_DIR").map_or_else(env::temp_dir, PathBuf::from);
  let path = dir.join(format!("mic-led-daemon-{}.png", std::process::id()));
  // Pango rendert leeren Text mit Breite 0
  let text = if text.is_empty() { " " } else { text };
  let status = Command::new(bin("PANGO_VIEW_BIN", "pango-view"))
    .args([
      "--no-display",
      "--pixels",
      "--margin=0",
      "--antialias=none",
      "--single-par",
    ])
    .arg(format!("--font={font}"))
    .arg(format!("--text={text}"))
    .arg(format!("--output={}", path.display()))
    .status()?;
  let png = fs::read(&path);
  let _ = fs::remove_file(&path);
  if !status.success() {
    return Err("pango-view fehlgeschlagen".into());
  }
  let crop = format!("{MAX_WIDTH}x0+0+0");
  let extent = format!("x{height}");
  magick(
    &[
      "png:-",
      "-background",
      "white",
      "-flatten",
      "-crop",
      &crop,
      "+repage",
      "-gravity",
      "West",
      "-extent",
      &extent,
      "-threshold",
      "50%",
    ],
    &png?,
  )
}

fn load_cover(url: &str) -> Result<Vec<u8>> {
  if !["file://", "http://", "https://"]
    .iter()
    .any(|scheme| url.starts_with(scheme))
  {
    return Err("keine unterstützte Cover-URL".into());
  }
  let output = Command::new(bin("CURL_BIN", "curl"))
    .args(["-q", "-sSfL", "--globoff", "--max-time", "5"])
    .args([
      "--proto",
      "=file,http,https",
      "--proto-redir",
      "=http,https",
    ])
    .args(["--max-filesize", &MAX_COVER_BYTES.to_string(), "--url", url])
    .output()?;
  if !output.status.success() {
    return Err(
      String::from_utf8_lossy(&output.stderr)
        .trim()
        .to_string()
        .into(),
    );
  }
  Ok(output.stdout)
}

/// Format fest vorgeben, damit ImageMagick keine Skriptformate wie SVG oder MVG errät.
fn cover_format(data: &[u8]) -> Option<&'static str> {
  match data {
    [0xFF, 0xD8, 0xFF, ..] => Some("jpeg:-[0]"),
    [0x89, b'P', b'N', b'G', ..] => Some("png:-[0]"),
    [
      b'R',
      b'I',
      b'F',
      b'F',
      _,
      _,
      _,
      _,
      b'W',
      b'E',
      b'B',
      b'P',
      ..,
    ] => Some("webp:-[0]"),
    _ => None,
  }
}

fn render_cover(data: &[u8]) -> Result<Bitmap> {
  let input = cover_format(data).ok_or("unbekanntes Bildformat")?;
  // PBM: 1 = schwarz, OLED: 1 = hell, daher -negate.
  // -remap statt -monochrome: -monochrome setzt hier nur eine harte Schwelle ohne Dithering
  magick(
    &[
      "-limit",
      "width",
      "8KP",
      "-limit",
      "height",
      "8KP",
      input,
      "-background",
      "black",
      "-flatten",
      "-resize",
      "64x64^",
      "-gravity",
      "center",
      "-extent",
      "64x64",
      "-colorspace",
      "Gray",
      "-clahe",
      "32x32%+128+2",
      "-contrast-stretch",
      "2%x2%",
      "-gamma",
      "0.7",
      "-unsharp",
      "0x1+2+0",
      "-dither",
      "FloydSteinberg",
      "-remap",
      "pattern:gray50",
      "-negate",
    ],
    data,
  )
}

fn magick(args: &[&str], input: &[u8]) -> Result<Bitmap> {
  let mut child = Command::new(bin("MAGICK_BIN", "magick"))
    .args(args)
    .arg("pbm:-")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()?;
  // magick liest die Eingabe ganz, bevor es schreibt. Schreibfehler zeigt der Exit-Status.
  let _ = child.stdin.take().ok_or("kein stdin")?.write_all(input);
  let output = child.wait_with_output()?;
  if !output.status.success() {
    return Err("magick fehlgeschlagen".into());
  }
  Bitmap::from_pbm(&output.stdout).ok_or_else(|| "ungültiges PBM".into())
}

struct Bitmap {
  width: usize,
  height: usize,
  rows: Vec<u8>, // MSB links, Zeilen auf ganze Bytes aufgefüllt
}

impl Bitmap {
  fn from_pbm(data: &[u8]) -> Option<Self> {
    let mut lines = data.splitn(3, |b| *b == b'\n');
    if lines.next()? != b"P4" {
      return None;
    }
    let (width, height) = str::from_utf8(lines.next()?).ok()?.split_once(' ')?;
    let (width, height) = (width.parse().ok()?, height.parse().ok()?);
    let rows = lines.next()?.to_vec();
    (rows.len() == usize::div_ceil(width, 8) * height).then_some(Self {
      width,
      height,
      rows,
    })
  }

  /// SSD1306-Pages: je Byte 8 Pixel untereinander, Bit 0 oben.
  fn pages(&self) -> Vec<u8> {
    let stride = self.width.div_ceil(8);
    let mut out = vec![0; self.width * self.height.div_ceil(8)];
    for y in 0..self.height {
      for x in 0..self.width {
        let bit = self.rows[y * stride + x / 8] >> (7 - x % 8) & 1;
        out[y / 8 * self.width + x] |= bit << (y % 8);
      }
    }
    out
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn record(status: &str, title: &str, name: &str) -> String {
    format!("\x1e{status}\x1f{title}\x1fC, D\x1fhttps://x/y.jpg\x1f{name}\x1f{name}.1\x1f\n")
  }

  #[test]
  fn picks_playing_player() {
    let shown = |output: String| playing(parse_players(&output));
    let output = record("Stopped", "WhatsApp", "x") + &record("Playing", "", "x");
    let song = shown(output + &record("Playing", "A\nB", "spotify")).unwrap();
    assert_eq!((song.title.as_str(), song.artist.as_str()), ("A B", "C, D"));
    assert_eq!(song.art_url, "https://x/y.jpg");
    assert_eq!(shown(record("Paused", "A", "x")), None);
    assert_eq!(shown(String::new()), None);

    let (browser, app) = (
      record("Playing", "Video", "chromium"),
      record("Playing", "Song", "io"),
    );
    assert_eq!(shown(format!("{browser}{app}")).unwrap().title, "Song");
    assert_eq!(shown(browser).unwrap().title, "Video");
  }

  #[test]
  fn picks_player_to_control() {
    let target = |output: &str, last: &str| control_target(parse_players(output), last);
    let browser = record("Playing", "Video", "chromium");
    let playing = browser.clone() + &record("Playing", "Song", "io");
    let paused = browser + &record("Paused", "Song", "io");
    assert_eq!(target(&playing, "").as_deref(), Some("io.1"));
    assert_eq!(target(&playing, "chromium.1").as_deref(), Some("io.1"));
    assert_eq!(target(&paused, "io.1").as_deref(), Some("io.1"));
    assert_eq!(target(&paused, "").as_deref(), Some("chromium.1"));
    let all_paused = record("Paused", "Video", "chromium") + &record("Paused", "Song", "io");
    assert_eq!(target(&all_paused, "").as_deref(), Some("io.1"));
    assert_eq!(target(&record("Stopped", "A", "x"), "x.1"), None);
  }

  #[test]
  fn converts_pbm_to_pages() {
    // 9x9: Pixel (0,0), (8,1) und (1,8)
    let mut pbm = b"P4\n9 9\n".to_vec();
    let mut rows = [0u8; 18];
    (rows[0], rows[3], rows[16]) = (0x80, 0x80, 0x40);
    pbm.extend(rows);
    let pages = Bitmap::from_pbm(&pbm).unwrap().pages();
    assert_eq!(
      pages,
      [1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1, 0, 0, 0, 0, 0, 0, 0]
    );
    assert!(Bitmap::from_pbm(b"P4\n9 9\nxx").is_none());
  }

  #[test]
  fn builds_packet() {
    let blank = |width: usize, height: usize| Bitmap {
      width,
      height,
      rows: vec![0; width.div_ceil(8) * height],
    };
    let out = packet(&blank(64, 64), &blank(300, 24), &blank(5, 16)).unwrap();
    assert_eq!(out[..5], [b'F', 44, 1, 5, 0]);
    assert_eq!(out.len(), 5 + 512 + 900 + 10);
    assert!(packet(&blank(64, 64), &blank(1025, 24), &blank(5, 16)).is_err());
  }

  #[test]
  fn rejects_script_formats() {
    assert_eq!(cover_format(b"<svg xmlns="), None);
    assert_eq!(cover_format(b"\x89PNG\r\n"), Some("png:-[0]"));
  }
}
