# ESP32-C6 PipeWire Microphone Status LED (`mic-status-c6`)

Ein Monorepo bestehend aus einer Bare-Metal Rust Firmware (`no_std`) für den **ESP32-C6 Super Mini** (`riscv32imac-unknown-none-elf`) und einem schlanken Linux-Daemon (`mic-led-daemon`) zur verzögerungsfreien Synchronisation des PipeWire-Mikrofon-Status über USB-Serial-JTAG, verpackt als **Nix Flake** inklusive NixOS-Modul.

---

## Projektstruktur

```text
mic-status-c6/
├── flake.nix                  # Baut Host-Paket, exportiert NixOS-Modul & DevShell
├── firmware/                  # Bare-Metal Rust (esp-hal 1.0) für ESP32-C6
│   ├── .cargo/
│   │   └── config.toml        # Target riscv32imac-unknown-none-elf, espflash Runner
│   ├── .clippy.toml           # Stack-Limit-Check (1024 Bytes)
│   ├── build.rs               # Linker-Skript (-Tlinkall.x)
│   ├── Cargo.toml             # ESP32-C6 Dependencies & MCU-Optimierungsprofile
│   └── src/
│       └── main.rs            # WS2812 LED (GPIO 8), RGB-LED (GPIO 2/3/18), OLED (GPIO 6/7), Taster (GPIO 0/1/19/20), UsbSerialJtag & Watchdog
└── host-daemon/               # Linux-Daemon (überwacht PipeWire & sendet per USB)
    ├── Cargo.toml
    ├── Cargo.lock
    └── src/
        ├── main.rs            # Serielle Verbindung, Mic-Status
        └── music.rs           # MPRIS-Abfrage, Rendern für das OLED
```

---

## LED-Statusfarben (GPIO 8)

| Byte | Zustand | Farbe |
| :--- | :--- | :--- |
| *(Boot)* | Wartet auf Host-Daemon | **Blau** (`0, 0, 255`) |
| `'M'` | Mikrofon Stummgeschaltet (`[MUTED]`) | **Rot** (`255, 0, 0`) |
| `'U'` | Mikrofon Aktiv (Unmuted) | **Grün** (`0, 255, 0`) |
| `'O'` | Aus | **Aus** (`0, 0, 0`) |
| `'H'` | Lebenszeichen, alle 2 s | unverändert |

Kommen 10 s lang keine Daten vom Daemon (PC aus oder im Standby), schaltet die Firmware LEDs und OLED ab. Beim nächsten Byte gehen sie wieder an. Tastendrücke in dieser Zeit werden verworfen.

Eine externe 4-Pin-RGB-LED (gemeinsame Kathode an **GND**, je Farbe ein Widerstand mit 220 bis 330 Ω) zeigt dieselben Farben.

## Pinbelegung (ESP32-C6 Super Mini)

| GPIO | Funktion |
| :--- | :--- |
| 0 | Taster Play/Pause |
| 1 | Taster nächster Titel |
| 2 | RGB-LED Grün |
| 3 | RGB-LED Rot |
| 6 | OLED SDA |
| 7 | OLED SCL |
| 8 | WS2812-LED (onboard) |
| 12, 13 | USB, nicht verwenden |
| 18 | RGB-LED Blau |
| 19 | Taster Mikrofon stumm/aktiv |
| 20 | Taster vorheriger Titel |

Frei: 14, 21, 22, 23. Eingeschränkt nutzbar: 4, 5, 9, 15 (Strapping-Pins) und 16, 17 (UART0).

## Taster

Jeder Taster liegt zwischen seinem GPIO und **GND** (interner Pull-up, 20 ms Entprellung). Bei Druck sendet die Firmware ein Byte, der Daemon führt den Befehl aus. Ohne laufenden Daemon haben die Taster keine Wirkung.

| GPIO | Byte | Befehl |
| :--- | :--- | :--- |
| 19 | `'T'` | `wpctl set-mute @DEFAULT_AUDIO_SOURCE@ toggle`, die LED folgt über `pactl subscribe` |
| 20 | `'<'` | `playerctl previous` |
| 0 | `'P'` | `playerctl play-pause` |
| 1 | `'>'` | `playerctl next` |

Die Musik-Taster steuern den angezeigten Player. Ist der zuletzt per Taster gesteuerte Player pausiert, hat er Vorrang, auch wenn nebenher ein Video läuft.

## OLED (128x64, SSD1306, I2C `0x3C`)

| OLED | ESP32-C6 |
| :--- | :--- |
| VCC | 3V3 |
| GND | GND |
| SDA | GPIO 6 |
| SCL | GPIO 7 |

Spielt ein MPRIS-Player, zeigt das OLED Cover, Titel, Artist und unten rechts ein kleines Mic-Symbol (bei Mute durchgestrichen). Zu lange Texte laufen als Laufschrift. Spielen mehrere Player, haben Musik-Apps Vorrang vor Browsern. Spielt nichts, erscheint nur ein großes Mic-Symbol. Ohne OLED funktionieren LED und Taster weiter.

Der Daemon rendert Texte und Cover auf dem PC (`playerctl`, `pango-view`, `magick`, `curl`, Noto-Schriften aus dem Flake). `http(s)`-Cover lädt er dafür von der URL, die der Player meldet.

| Byte | Richtung | Bedeutung |
| :--- | :--- | :--- |
| `'F'` + Paket | Host an Gerät | Neuer Song: Breite Titel und Breite Artist (je `u16` LE, 1 bis 1024), Cover (64x64), Titel (24 px hoch), Artist (16 px hoch), alle im SSD1306-Page-Format |
| `'I'` | Host an Gerät | Keine Musik |
| `'R'` | Gerät an Host | Firmware gestartet, Host sendet Mic-Status und Musik erneut |

> **Hinweis zu GRB / RGB**: `esp-hal-smartled` sendet standardmäßig im `GRB`-Protokoll. Falls dein C6 Super Mini Board `RGB` erwartet und Rot/Grün vertauscht sind, tausche die ersten beiden Werte in `RGB8::new(...)` in `firmware/src/main.rs`.

---

## Schritt-für-Schritt Inbetriebnahme unter NixOS

### 1. ESP32-C6 Firmware bauen & flashen

Stecke den ESP32-C6 Super Mini per USB an und starte die Nix-Entwicklungsumgebung:

```bash
cd mic-status-c6
nix develop
cd firmware
cargo run --release
```

`espflash` kompiliert den `no_std`-Code für RISC-V und flasht ihn direkt über `/dev/ttyACM0`. Direkt nach dem Flashen leuchtet die Onboard-LED **blau** (Wartezustand, ohne Daemon höchstens 10 s).

### 2. NixOS-Modul einbinden

Füge das Repo zu deinen System-Flake-Inputs hinzu (oder importiere das Modul direkt in deiner NixOS-Konfiguration):

```nix
{
  imports = [ inputs.mic-status-c6.nixosModules.default ];
  services.esp32-mic-led.enable = true;
}
```

### 3. System aktivieren

Nach einem `sudo nixos-rebuild switch` und kurzem Ab- und Anstecken des ESP32-C6 greift die udev-Regel (`/dev/esp32-mic-led` erscheint) und der Systemd-User-Service schaltet die LED sofort auf **Grün** (Unmuted) oder **Rot** (Muted).
