use std::{
  env,
  io::{BufRead, BufReader, Read, Write},
  process::{Child, Command, Stdio},
  sync::mpsc::{Receiver, Sender, channel},
  thread,
  time::{Duration, Instant},
};

mod music;

// Firmware schaltet LEDs und OLED nach 10 s ohne Daten ab
const HEARTBEAT: Duration = Duration::from_secs(2);

type Port = Box<dyn serialport::SerialPort>;

enum Event {
  Mic,
  Music(Vec<u8>),
  Ready,
  Tick,
  Lost(String),
}

fn is_mic_muted(wpctl_bin: &str) -> Option<bool> {
  let output = Command::new(wpctl_bin)
    .args(["get-volume", "@DEFAULT_AUDIO_SOURCE@"])
    .output()
    .ok()?;
  if !output.status.success() {
    return None;
  }
  let stdout = String::from_utf8_lossy(&output.stdout);
  Some(stdout.contains("[MUTED]"))
}

fn send_current_state(port: &mut Port, wpctl_bin: &str) -> std::io::Result<()> {
  if let Some(muted) = is_mic_muted(wpctl_bin) {
    let byte = if muted { b"M" } else { b"U" };
    port.write_all(byte)?;
    port.flush()?;
  }
  Ok(())
}

/// Startet `command` und ruft `on_line` je Ausgabezeile auf, bis es false liefert.
fn watch_lines(
  mut command: Command,
  tx: Sender<Event>,
  mut on_line: impl FnMut(&str) -> bool + Send + 'static,
) -> std::io::Result<Child> {
  let mut child = command.stdout(Stdio::piped()).spawn()?;
  let name = command.get_program().to_string_lossy().into_owned();
  if let Some(stdout) = child.stdout.take() {
    thread::spawn(move || {
      for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
        if !on_line(&String::from_utf8_lossy(&line)) {
          return;
        }
      }
      let _ = tx.send(Event::Lost(format!("{name} beendet")));
    });
  }
  Ok(child)
}

fn read_device(mut reader: Port, wpctl_bin: &str, tx: &Sender<Event>) {
  let mut buf = [0u8; 16];
  let mut last_player = String::new();
  loop {
    let event = match reader.read(&mut buf) {
      Ok(0) => Event::Lost("Gerät getrennt".to_string()),
      // Nur reine Befehle: der Boot-Text des ESP enthält ebenfalls 'T'
      Ok(n) if buf[..n].iter().all(|b| b"TR<P>".contains(b)) => {
        for byte in &buf[..n] {
          match byte {
            // LED folgt über pactl subscribe
            b'T' => {
              let _ = Command::new(wpctl_bin)
                .args(["set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"])
                .status();
            }
            b'<' => music::control("previous", &mut last_player),
            b'P' => music::control("play-pause", &mut last_player),
            b'>' => music::control("next", &mut last_player),
            _ => {}
          }
        }
        if buf[..n].contains(&b'R') {
          Event::Ready
        } else {
          Event::Tick
        }
      }
      Ok(_) => Event::Tick,
      Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Event::Tick,
      Err(e) => Event::Lost(e.to_string()),
    };
    let lost = matches!(event, Event::Lost(_));
    // Tick bemerkt spätestens nach dem Timeout, dass der Hauptthread die Verbindung aufgegeben hat
    if tx.send(event).is_err() || lost {
      return;
    }
  }
}

/// Schreibt alle Ereignisse auf den Port. Endet erst, wenn die Verbindung verloren ist.
fn handle_events(port: &mut Port, wpctl_bin: &str, rx: &Receiver<Event>) -> std::io::Result<()> {
  let mut screen = music::IDLE.to_vec();
  let mut last_heartbeat = Instant::now();
  send_current_state(port, wpctl_bin)?;
  // Das Gerät kann noch einen Song von vor dem PC-Neustart anzeigen
  port.write_all(&screen)?;
  for event in rx {
    match event {
      Event::Mic => send_current_state(port, wpctl_bin)?,
      Event::Music(new) => {
        screen = new;
        port.write_all(&screen)?;
      }
      Event::Ready => {
        // Firmware verwirft ein angefangenes Paket nach 200 ms
        thread::sleep(Duration::from_millis(300));
        send_current_state(port, wpctl_bin)?;
        port.write_all(&screen)?;
      }
      // Kommt durch den Lese-Timeout mindestens alle 500 ms
      Event::Tick => {
        if last_heartbeat.elapsed() >= HEARTBEAT {
          last_heartbeat = Instant::now();
          port.write_all(b"H")?;
        }
      }
      Event::Lost(reason) => return Err(std::io::Error::other(reason)),
    }
  }
  Ok(())
}

fn run(mut port: Port, wpctl_bin: &str, pactl_bin: &str) -> std::io::Result<()> {
  let (tx, rx) = channel();
  let reader = port.try_clone()?;
  let mut children = Vec::new();

  // pactl subscribe für verzögerungsfreie Events
  let mut pactl = Command::new(pactl_bin);
  pactl.arg("subscribe");
  let mic_tx = tx.clone();
  children.push(watch_lines(pactl, tx.clone(), move |line| {
    !(line.contains("source") || line.contains("server")) || mic_tx.send(Event::Mic).is_ok()
  })?);

  let music_tx = tx.clone();
  let mut shown = None;
  match watch_lines(music::follow_command(), tx.clone(), move |_| {
    let song = music::current_song();
    if song == shown {
      return true;
    }
    let screen = song.as_ref().map_or_else(
      || music::IDLE.to_vec(),
      |song| {
        music::render(song).unwrap_or_else(|e| {
          eprintln!("Song nicht darstellbar: {e}");
          music::IDLE.to_vec()
        })
      },
    );
    shown = song;
    music_tx.send(Event::Music(screen)).is_ok()
  }) {
    Ok(child) => children.push(child),
    Err(e) => eprintln!("playerctl nicht verfügbar, OLED zeigt nur den Mic-Status: {e}"),
  }

  let reader_bin = wpctl_bin.to_string();
  let reader = thread::spawn(move || read_device(reader, &reader_bin, &tx));

  let result = handle_events(&mut port, wpctl_bin, &rx);
  drop(rx);
  for mut child in children {
    let _ = child.kill();
    let _ = child.wait();
  }
  // Der Lese-Thread hält den Port offen; vor dem Neuverbinden muss er zu sein
  let _ = reader.join();
  result
}

fn main() {
  let device_path = env::var("MIC_LED_PORT").unwrap_or_else(|_| "/dev/esp32-mic-led".to_string());
  let wpctl_bin = env::var("WPCTL_BIN").unwrap_or_else(|_| "wpctl".to_string());
  let pactl_bin = env::var("PACTL_BIN").unwrap_or_else(|_| "pactl".to_string());

  println!("Starte mic-led-daemon auf Port {}...", device_path);

  loop {
    // Schlägt fehl, solange das Gerät nicht eingesteckt ist
    if let Ok(port) = serialport::new(&device_path, 115_200)
      .timeout(Duration::from_millis(500))
      .open()
    {
      println!("Verbunden mit {}. Synchronisiere Status...", device_path);
      if let Err(e) = run(port, &wpctl_bin, &pactl_bin) {
        eprintln!("Serielle Verbindung verloren: {}", e);
      }
    }
    thread::sleep(Duration::from_secs(2));
  }
}
