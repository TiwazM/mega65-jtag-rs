//! `m65rs`: command line front end for the `mega65` crate.

use std::io::{IsTerminal, Read, Write};
use std::time::Duration;

use anyhow::{bail, Context};
use clap::{Args, Parser, Subcommand};

use mega65::fat32::{Allocation, Fat32};
use mega65::jtag::xilinx::{part_name, Bitstream};
use mega65::jtag::Jtag;
use mega65::machine::{Machine, Prg};
use mega65::monitor::Monitor;
use mega65::screen::VideoState;
use mega65::sdcard::{BlockDevice, DirectSd, HelperSd};
use mega65::{hexdump, parse_hex, parse_num, transport};

#[derive(Parser)]
#[command(name = "m65rs", version, about = "Develop and debug on a MEGA65 over its JTAG/serial-monitor link")]
struct Cli {
    /// Serial device (or `tcp[:host:port]` for Xemu). Autodetected if omitted.
    #[arg(short = 'l', long, global = true, env = "M65_DEVICE")]
    device: Option<String>,
    /// Serial speed in bits per second.
    #[arg(short = 's', long, global = true, default_value_t = transport::DEFAULT_BAUD, env = "M65_BAUD")]
    baud: u32,
    /// Label file (VICE `al`, KickAssembler .label, ACME/64tass `name = $addr`, ca65 dbg)
    /// so addresses can be given and shown as names.
    #[arg(long, global = true, env = "M65_SYMBOLS")]
    symbols: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List serial ports and JTAG adapters.
    Ports,
    /// Show connection, CPU registers and core/ROM versions.
    Info,
    /// Read one byte.
    Peek { addr: String },
    /// Write bytes starting at an address.
    Poke { addr: String, values: Vec<String> },
    /// Hex dump memory.
    Dump {
        addr: String,
        #[arg(default_value = "256")]
        len: String,
    },
    /// Fill [start, end) with a byte value.
    Fill { start: String, end: String, value: String },
    /// Write a binary file to memory. Use FILE@ADDR, or give --addr.
    Load {
        file: String,
        #[arg(long)]
        addr: Option<String>,
    },
    /// Save a memory range to a file.
    Save {
        start: String,
        end: String,
        file: String,
        /// Prefix a 2 byte PRG load address.
        #[arg(long)]
        prg: bool,
        /// Read while the CPU keeps running (no consistent snapshot, but no freeze).
        #[arg(long)]
        no_pause: bool,
    },
    /// Load a PRG (and optionally RUN it) as a program would be LOADed.
    Prg {
        file: String,
        /// Type RUN after loading.
        #[arg(short, long)]
        run: bool,
        /// Honour the load address in the file instead of the BASIC start.
        #[arg(short = 'b', long)]
        binary: bool,
        /// Jump straight to this hex address instead of RUN.
        #[arg(long)]
        jump: Option<String>,
        /// Leave the CPU halted afterwards.
        #[arg(long)]
        halt: bool,
    },
    /// Show CPU registers.
    Regs,
    /// Halt the CPU.
    Stop,
    /// Resume the CPU (optionally at an address).
    Go { addr: Option<String> },
    /// Single-step N instructions, printing registers.
    Step {
        #[arg(default_value_t = 1)]
        count: usize,
        /// Disable IRQs first so stepping stays in your code.
        #[arg(long)]
        no_irq: bool,
    },
    /// Xemu (ai-agent build) only: run exactly N video frames with the current inputs, pause, and print the registers.
    Frames {
        #[arg(default_value_t = 1)]
        count: u32,
        /// No real-time pacing while the frames run (as fast as the host can).
        #[arg(long)]
        fast: bool,
    },
    /// Xemu (ai-agent build) only: hold joystick inputs until the next `joy`, e.g. `joy 2 left fire`; `joy 2 none` releases.
    Joy {
        /// Joystick port, 1 or 2.
        port: u8,
        /// up, down, left, right, fire, none
        inputs: Vec<String>,
    },
    /// Xemu (ai-agent build) only: run at full host speed (`fast`) or in real time (`normal`).
    Speed { mode: String },
    /// Set a breakpoint and wait for it (or `clear`).
    Break {
        addr: String,
        /// Don't wait, just arm it and exit.
        #[arg(long)]
        no_wait: bool,
        /// Give up after this many seconds.
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Set a memory write watchpoint (28-bit address) and wait for it (or `clear`).
    Watch {
        addr: String,
        #[arg(long)]
        no_wait: bool,
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Disassemble at an address (prefix 777 for the CPU's banked view).
    Dis {
        addr: String,
        /// Pages of roughly 16 instructions.
        #[arg(default_value_t = 1)]
        pages: usize,
        /// Decode on the host instead of asking the monitor (always used for Xemu).
        #[arg(long)]
        local: bool,
    },
    /// Disassemble a PRG or binary file on the host (no hardware needed).
    DisasmFile {
        file: String,
        /// Load address for raw binaries (PRG files carry their own).
        #[arg(long)]
        addr: Option<String>,
        /// Start at this offset into the file's address space.
        #[arg(long)]
        from: Option<String>,
    },
    /// Statistical profiler: sample the PC for a while and show the hottest addresses.
    Profile {
        /// Seconds to sample.
        #[arg(default_value_t = 5)]
        seconds: u64,
        /// Bucket size in bytes (1 = exact addresses).
        #[arg(long, default_value_t = 16)]
        bucket: u32,
        /// Number of buckets to show.
        #[arg(long, default_value_t = 25)]
        top: usize,
    },
    /// Sample one byte as fast as possible and report how often it changes
    /// (e.g. a frame counter or buffer index gives the frame rate).
    Sample {
        addr: String,
        #[arg(default_value_t = 5)]
        seconds: u64,
    },
    /// Watch a per-frame byte for frame-rate dips and profile the PC during them.
    /// Each second: count changes of ADDR for 700 ms, then sample the PC for 300 ms;
    /// the samples are binned as "normal" or "dip" by that second's rate.
    FpsProfile {
        addr: String,
        #[arg(default_value_t = 300)]
        seconds: u64,
        /// Changes per second below which a second counts as a dip.
        #[arg(long, default_value_t = 50)]
        threshold: u32,
        #[arg(long, default_value_t = 16)]
        bucket: u32,
        #[arg(long, default_value_t = 20)]
        top: usize,
    },
    /// Find bytes that change once per frame (frame counters, buffer flags)
    /// for use with `sample`, `fps-profile` and Studio's profiler.
    FindFlag {
        /// Range to scan (CPU view by default).
        #[arg(long, default_value = "7770200")]
        start: String,
        #[arg(long, default_value = "777d000")]
        end: String,
        #[arg(long, default_value_t = 4)]
        passes: usize,
    },
    /// Action Replay-style memory search: find a game variable by its value,
    /// then narrow the list as it changes. Interactive: each line is a filter
    /// (`5` or `=5` equal, `!=5`, `?` unknown, `+` increased, `-` decreased,
    /// `+3` up by 3, `=` unchanged, `!` changed), `list`, `reset`, `quit`.
    /// The CPU is never stopped and nothing is written.
    Search {
        /// Filters to apply before the prompt (e.g. `? + -`, with --frames between them on Xemu).
        steps: Vec<String>,
        /// Range to search (28-bit addresses; chip RAM, attic RAM at 8000000, colour RAM at FF80000).
        #[arg(long, default_value = "0")]
        start: String,
        #[arg(long, default_value = "10000")]
        end: String,
        /// Compare 16-bit little-endian words instead of bytes.
        #[arg(long)]
        word: bool,
        /// Xemu (ai-agent build): run this many frames before each step given on the command line.
        #[arg(long)]
        frames: Option<u32>,
    },
    /// Decode a DMAgic job list at an address (on the machine, or in --file).
    DmaList {
        addr: String,
        /// Read the list from a memory snapshot file instead of the machine.
        #[arg(long)]
        file: Option<String>,
        /// Base address of the snapshot file.
        #[arg(long, default_value = "0")]
        file_addr: String,
        /// Assume F018A 11-byte jobs when the list sets no format option.
        #[arg(long)]
        f018a: bool,
    },
    /// Reset the MEGA65.
    Reset,
    /// Send a raw monitor command and print the reply.
    Raw { line: Vec<String> },
    /// Interactive monitor terminal.
    Monitor,
    /// Capture the screen as text, ANSI colour text, or PNG.
    Screenshot {
        /// PNG file to write.
        #[arg(short, long)]
        png: Option<String>,
        /// Plain text, no colours.
        #[arg(long)]
        plain: bool,
    },
    /// Type text with the virtual keyboard. `~M` RETURN, `~C` RUN/STOP, `~D/~U/~L/~R` cursor,
    /// `~H` HOME, `~T` DEL, `~1 ~3 ~5 ~7` F-keys, `~z` pause 1s.
    Type {
        text: String,
        /// Press RETURN at the end.
        #[arg(short, long)]
        ret: bool,
        /// Stuff the KERNAL keyboard buffer instead (faster, BASIC prompt only).
        #[arg(long)]
        buffer: bool,
    },
    /// Switch to C64 mode.
    Go64,
    /// Switch video to PAL (50Hz).
    Pal,
    /// Switch video to NTSC (60Hz).
    Ntsc,
    /// Show or switch the CRT scanline emulation (on/off) until the next reset.
    Scanlines { state: Option<String> },
    /// Show the Hypervisor's DOS and process state.
    Hyppo,
    /// Soft-reboot the FPGA into a core slot (0-7) or flash address. Does not write flash.
    Bootslot { slot: String },
    /// Serve a local D81 image as the internal drive (virtual F011).
    Vf011 { d81: String },
    /// SD card file access.
    Sd(SdArgs),
    /// BASIC source files: send a .bas/.txt file to the MEGA65 as a runnable
    /// program, tokenize one to a PRG, or list a program.
    #[command(subcommand)]
    Basic(BasicCmd),
    /// JTAG: adapter and FPGA operations.
    Jtag(JtagArgs),
    /// Live HDMI picture from a USB capture card (no serial port needed).
    #[command(subcommand)]
    Live(LiveCmd),
}

#[derive(Subcommand)]
enum LiveCmd {
    /// List the video inputs (capture cards first).
    List,
    /// Save the current HDMI picture as a PNG.
    Grab {
        /// PNG file to write.
        #[arg(short, long, default_value = "mega65-hdmi.png")]
        output: String,
        /// Video input name (part of it is enough) or number; default: the
        /// first that looks like a capture card.
        #[arg(short, long)]
        device: Option<String>,
        /// Frames to skip first (the card can send black frames while it settles).
        #[arg(long, default_value_t = 10)]
        skip: usize,
    },
    /// Record the HDMI sound from the capture card to a WAV file (stereo,
    /// at the card's rate). Ctrl-C stops early; the file stays valid. On
    /// macOS a shell without microphone permission hangs or records silence: use
    /// `m65-studio --record-audio` from the app bundle instead.
    Record {
        /// WAV file to write.
        #[arg(short, long, default_value = "mega65-hdmi.wav")]
        output: String,
        /// Seconds to record (default: until Ctrl-C).
        #[arg(short, long)]
        seconds: Option<f64>,
        /// Sound input name (part of it is enough); default: the first that
        /// looks like a capture card.
        #[arg(short, long)]
        device: Option<String>,
        /// Write 32-bit float samples instead of 16-bit PCM.
        #[arg(long)]
        float: bool,
        /// Start the file at the first sample at least this loud (0..1, e.g.
        /// 0.001), so it lines up with the start of the sound.
        #[arg(long, value_name = "LEVEL")]
        wait: Option<f32>,
    },
    /// Record picture and sound from the capture card as an MP4 movie
    /// (H.264 + AAC). Needs ffmpeg installed. On macOS run it as
    /// `m65-studio --record-movie` from the app bundle, which has the camera
    /// and microphone permission.
    Movie {
        /// MP4 file to write.
        #[arg(short, long, default_value = "mega65-hdmi.mp4")]
        output: String,
        /// Seconds to record.
        #[arg(short, long, default_value_t = 10.0)]
        seconds: f64,
        /// Video input name (part of it is enough) or number; default: the
        /// first that looks like a capture card.
        #[arg(short, long)]
        device: Option<String>,
        /// Picture only.
        #[arg(long)]
        no_sound: bool,
        /// Squeeze the picture to 4:3 (a MEGA65 set to 4:3 that the card stretches to 16:9).
        #[arg(long = "4-3")]
        four_three: bool,
        /// Move the sound this many milliseconds later (negative: earlier).
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        av_offset: f64,
        /// ffmpeg program to use (default: PATH, Homebrew or winget folders, $M65_FFMPEG).
        #[arg(long)]
        ffmpeg: Option<String>,
    },
}

#[derive(Args)]
struct BasicOpts {
    /// Keep upper/lower case in strings, REM and DATA for the lower-case
    /// character set (capitals become SHIFTed letters).
    #[arg(long)]
    mixed_case: bool,
    /// Leave `PRINT #` / `INPUT #` / `?#` as BASIC itself would read them
    /// (a syntax error) instead of making them PRINT#/INPUT#.
    #[arg(long)]
    no_fix_hash: bool,
    /// First line number and step for sources without line numbers.
    #[arg(long, default_value_t = 10)]
    start: u16,
    #[arg(long, default_value_t = 10)]
    step: u16,
}

impl BasicOpts {
    fn options(&self, c64: bool) -> mega65::basic::Options {
        mega65::basic::Options {
            case: if self.mixed_case { mega65::basic::CaseMode::Mixed } else { mega65::basic::CaseMode::Upper },
            auto_start: self.start,
            auto_step: self.step,
            fix_hash: !self.no_fix_hash,
            c64,
        }
    }
}

#[derive(Subcommand)]
enum BasicCmd {
    /// Tokenize a source file and put it in BASIC memory on the MEGA65, check
    /// it by reading it back, and optionally save and RUN it. BASIC must be at
    /// its READY prompt.
    Send {
        file: String,
        #[command(flatten)]
        opts: BasicOpts,
        /// Type the lines in through the keyboard buffer so the MEGA65's own
        /// tokenizer is used, then compare with the PC's (slow cross-check).
        #[arg(long = "type")]
        type_in: bool,
        /// DSAVE the program on the MEGA65 under this name afterwards (never
        /// replaces an existing file).
        #[arg(long)]
        save: Option<String>,
        /// RUN it afterwards.
        #[arg(short, long)]
        run: bool,
    },
    /// Tokenize a source file into a PRG on the PC (no hardware needed).
    Tokenize {
        file: String,
        /// Output PRG (default: the source name with .prg).
        #[arg(short, long)]
        output: Option<String>,
        /// C64 BASIC V2 at $0801 instead of BASIC 65 at $2001.
        #[arg(long)]
        c64: bool,
        #[command(flatten)]
        opts: BasicOpts,
    },
    /// List a PRG file, or the program in the MEGA65's memory when no file is given.
    List {
        file: Option<String>,
        /// Show strings for the lower-case character set.
        #[arg(long)]
        mixed_case: bool,
    },
}

#[derive(Args)]
struct SdArgs {
    /// Use direct SD register access rather than uploading the helper program
    /// (slow, but leaves memory untouched).
    #[arg(long, global = true)]
    direct: bool,
    /// Upload the helper even if a program is loaded in memory.
    #[arg(long, global = true)]
    force: bool,
    /// Leave the helper running on the MEGA65 (faster next time).
    #[arg(long, global = true)]
    keep: bool,
    /// Use the MEGA65's Ethernet port instead of the USB/JTAG cable. Turn on
    /// remote control first with SHIFT+£ (the power light blinks). Needs no
    /// IP setup: works on a home network or a direct cable. Resets the MEGA65
    /// when it starts, and again when it finishes unless --keep.
    #[arg(long, global = true)]
    eth: bool,
    /// The MEGA65's IPv6 address, e.g. fe80::1%en0 (default: wait for it to announce itself).
    #[arg(long, global = true, value_name = "ADDR")]
    eth_addr: Option<String>,
    /// Only look for the MEGA65 on this network interface (name or index).
    #[arg(long, global = true, value_name = "IF")]
    eth_if: Option<String>,
    /// Ethernet requests in flight at once (default: 28 on R3-R6, 3 otherwise).
    #[arg(long, global = true, value_name = "N")]
    eth_window: Option<usize>,
    /// Experimental: start the helper variant that reads back only the first
    /// and last sector of each 64 KB write batch (faster uploads, lighter check).
    #[arg(long, global = true)]
    eth_light_check: bool,
    #[command(subcommand)]
    cmd: SdCmd,
}

#[derive(Subcommand)]
enum SdCmd {
    /// List a directory.
    Dir {
        path: Option<String>,
        /// Include dot files and hidden entries.
        #[arg(short, long)]
        all: bool,
    },
    /// Download a file.
    Get { remote: String, local: Option<String> },
    /// Upload a file. It goes in one unbroken run of clusters when the card
    /// has one; disk images (.d81 etc.) must, so they fail if it has none.
    Put {
        local: String,
        remote: Option<String>,
        /// Fail rather than store the file fragmented.
        #[arg(long, conflicts_with = "fragmented")]
        contiguous: bool,
        /// Take free clusters in order from the next-free hint, as older
        /// versions did, even for disk images.
        #[arg(long)]
        fragmented: bool,
    },
    /// Delete a file or (recursively, with -r) a directory.
    Del {
        path: String,
        #[arg(short, long)]
        recursive: bool,
    },
    /// Create a directory.
    Mkdir { path: String },
    /// Rename within the same directory.
    Rename { from: String, to: String },
    /// Free space (from FSInfo; --scan walks the whole FAT, which is slow).
    Df {
        #[arg(long)]
        scan: bool,
    },
    /// Partition and filesystem info.
    Info,
    /// Hex dump a raw sector.
    Sector { number: String },
    /// Mount a D81 from the card's root directory (helper mode only).
    Mount { name: String },
    /// Print a file's cluster chain.
    Clusters { path: String },
    /// Self-check of SD multi-sector writes: rewrites a run of this file's own
    /// sectors with identical data and verifies the run and its neighbours.
    VerifyMultiwrite { path: String },
}

#[derive(Args)]
struct JtagArgs {
    /// Select an adapter by serial or bus:address.
    #[arg(long, global = true)]
    adapter: Option<String>,
    #[command(subcommand)]
    cmd: JtagCmd,
}

#[derive(Subcommand)]
enum JtagCmd {
    /// List FTDI adapters.
    List,
    /// Read the FPGA IDCODE.
    Idcode,
    /// Show what a .bit file contains without touching hardware.
    Bitinfo { file: String },
    /// Load a .bit bitstream into the FPGA (volatile; flash is untouched).
    Bit {
        file: String,
        /// Desync the configuration engine afterwards (breaks MEGAFLASH's JTAG detection).
        #[arg(long)]
        desync: bool,
    },
}

fn list_basic(mem: &[u8], start: u16, mixed: bool) -> anyhow::Result<()> {
    let kw = mega65::basic::Keywords::basic65();
    let case = if mixed { mega65::basic::CaseMode::Mixed } else { mega65::basic::CaseMode::Upper };
    for (n, t) in mega65::basic::parse_memory(mem, start).map_err(anyhow::Error::msg)? {
        println!("{n} {}", mega65::basic::detokenize(&t, &kw, case));
    }
    Ok(())
}

fn connect(cli: &Cli) -> anyhow::Result<Monitor> {
    let dev = match &cli.device {
        Some(d) => d.clone(),
        None => transport::autodetect_port().context("no serial port given and none autodetected; see `m65rs ports`")?,
    };
    Monitor::connect(&dev, cli.baud).with_context(|| format!("connecting to {dev}"))
}

fn load_symbols(cli: &Cli) -> anyhow::Result<mega65::symbols::SymbolTable> {
    match &cli.symbols {
        Some(p) => Ok(mega65::symbols::SymbolTable::load(std::path::Path::new(p))?),
        None => Ok(Default::default()),
    }
}

fn main() -> anyhow::Result<()> {
    // Die quietly when piped into `head` instead of panicking on EPIPE.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let syms = load_symbols(&cli)?;
    match &cli.cmd {
        Cmd::Ports => {
            println!("Serial ports:");
            for p in transport::list_ports() {
                println!("  {}{}  {}", p.path, if p.likely_mega65 { " *" } else { "  " }, p.description);
            }
            println!("JTAG adapters:");
            match mega65::jtag::mpsse::list_devices() {
                Ok(v) if v.is_empty() => println!("  (none)"),
                Ok(v) => v.iter().for_each(|d| println!("  {d}")),
                Err(e) => println!("  error: {e}"),
            }
            if let Some(p) = transport::autodetect_port() {
                println!("Default serial port: {p}");
            }
            Ok(())
        }
        Cmd::Jtag(j) => jtag_cmd(j),
        Cmd::Live(LiveCmd::List) => {
            for d in mega65::live::list()? {
                println!("{:>2}  {}{}  {}", d.index, d.name, if d.looks_like_capture_card() { " *" } else { "" }, d.description);
            }
            match mega65::live_audio::device_names() {
                Ok(n) => println!("audio devices: {}", n.join(", ")),
                Err(e) => println!("audio devices: {e:#}"),
            }
            Ok(())
        }
        Cmd::Live(LiveCmd::Grab { output, device, skip }) => {
            let d = mega65::live::pick(device.as_deref())?;
            let f = mega65::live::grab(&d, *skip)?;
            f.save_png(std::path::Path::new(output))?;
            println!("wrote {output} ({}x{} from {})", f.width, f.height, d.name);
            Ok(())
        }
        Cmd::Live(LiveCmd::Record { output, seconds, device, float, wait }) => {
            use mega65::live_audio::{AudioRecorder, RecordOptions, WavFormat};
            let opts = RecordOptions {
                hint: device.clone().unwrap_or_default(),
                format: if *float { WavFormat::Float32 } else { WavFormat::Pcm16 },
                max_seconds: *seconds,
                wait_for_sound: *wait,
            };
            let r = AudioRecorder::start(output, &opts)?;
            eprintln!("recording {} Hz stereo from {} to {output}{}", r.rate, r.device, if seconds.is_none() { " (Ctrl-C stops)" } else { "" });
            let mut waited = false;
            while !r.finished() {
                if r.waiting() && !waited {
                    eprintln!("waiting for sound…");
                    waited = true;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let s = r.stop()?;
            println!("wrote {output}: {:.2} s, {} frames at {} Hz, peak {:.4}{}", s.seconds(), s.frames, s.rate, s.peak, if s.peak == 0.0 { " (SILENT)" } else { "" });
            Ok(())
        }
        Cmd::Live(LiveCmd::Movie { output, seconds, device, no_sound, four_three, av_offset, ffmpeg }) => {
            use mega65::live_movie::{MovieOptions, MovieRecorder};
            let d = mega65::live::pick(device.as_deref())?;
            let s = mega65::live::LiveStream::start(d, || {});
            let opts = MovieOptions { ffmpeg: ffmpeg.as_ref().map(Into::into), sound: !*no_sound, av_offset_ms: *av_offset, max_seconds: Some(*seconds), aspect: four_three.then_some(4.0 / 3.0), ..Default::default() };
            // Wait for the stream to open so the frame rate is known.
            let t = std::time::Instant::now();
            while s.frame_rate() == 0 && !s.finished() && t.elapsed() < std::time::Duration::from_secs(10) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if let Some(e) = s.error() {
                bail!("{e}");
            }
            let r = MovieRecorder::start(&s, output, &opts)?;
            eprintln!("recording {seconds} s to {output} ({}, {} fps{})", r.encoder.label(), r.fps, if r.has_sound() { ", with sound" } else { ", no sound" });
            if let Some(p) = r.sound_problem() {
                eprintln!("sound: {p}");
            }
            while !r.finished() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let m = r.stop()?;
            println!(
                "wrote {output}: {}x{} {:.2} s at {} fps, {} frames repeated, {:.1} MB, sound {} (shift {:+.0} ms, peak {:.3})",
                m.width, m.height, m.seconds(), m.fps, m.repeated, m.bytes as f64 / 1e6,
                m.sound.as_deref().unwrap_or("none"), m.sound_shift * 1000.0, m.peak
            );
            Ok(())
        }
        Cmd::DisasmFile { file, addr, from } => {
            let bytes = std::fs::read(file)?;
            let (base, data) = match addr {
                Some(a) => (parse_hex(a).map_err(anyhow::Error::msg)?, &bytes[..]),
                None => (u16::from_le_bytes([bytes[0], bytes[1]]) as u32, &bytes[2..]),
            };
            let start = match from { Some(f) => syms.resolve(f).map_err(anyhow::Error::msg)?, None => base };
            let off = (start - base) as usize;
            for i in mega65::disasm::disassemble(start, &data[off.min(data.len())..]) {
                for n in syms.names_at(i.addr & 0xffff) {
                    println!("{n}:");
                }
                println!("{}", i.format_with(false, Some(&syms)));
            }
            Ok(())
        }
        Cmd::DmaList { addr, file: Some(f), file_addr, f018a } => {
            let bytes = std::fs::read(f)?;
            let base = parse_hex(file_addr).map_err(anyhow::Error::msg)?;
            let a = syms.resolve(addr).map_err(anyhow::Error::msg)?;
            let off = (a - base) as usize;
            let l = mega65::dma::decode(&bytes[off.min(bytes.len())..], !f018a);
            print!("{}", l.describe(a));
            Ok(())
        }
        Cmd::Sd(s) => sd_cmd(&cli, s),
        Cmd::Basic(BasicCmd::Tokenize { file, output, c64, opts }) => {
            let src = mega65::basic::decode_source(&std::fs::read(file).with_context(|| file.clone())?);
            let kw = mega65::basic::Keywords::basic65();
            let prog = match mega65::basic::tokenize(&src, &kw, &opts.options(*c64)) {
                Ok(p) => p,
                Err(errs) => {
                    errs.iter().for_each(|e| eprintln!("{file}: {e}"));
                    bail!("{} error(s)", errs.len());
                }
            };
            prog.warnings.iter().for_each(|w| eprintln!("{file}: {w}"));
            let out = output.clone().unwrap_or_else(|| std::path::Path::new(file).with_extension("prg").to_string_lossy().into_owned());
            let start = if *c64 { 0x0801 } else { 0x2001 };
            let prg = prog.prg(start);
            std::fs::write(&out, &prg)?;
            println!("{} lines, {} bytes -> {out}", prog.lines.len(), prg.len() - 2);
            Ok(())
        }
        Cmd::Basic(BasicCmd::List { file: Some(f), mixed_case }) => {
            let b = std::fs::read(f).with_context(|| f.clone())?;
            anyhow::ensure!(b.len() >= 4, "{f} is too short for a PRG");
            let start = u16::from_le_bytes([b[0], b[1]]);
            list_basic(&b[2..], start, *mixed_case)
        }
        _ => {
            let mon = connect(&cli)?;
            run(cli.cmd, Machine::new(mon), &syms)
        }
    }
}

fn run(cmd: Cmd, mut mach: Machine, syms: &mega65::symbols::SymbolTable) -> anyhow::Result<()> {
    // Addresses may be symbols when a label file is loaded.
    let hx = |s: &str| syms.resolve(s).map_err(anyhow::Error::msg);
    match cmd {
        Cmd::Info => {
            println!("connected to {}", mach.mon.describe());
            let r = mach.mon.registers()?;
            println!("{r}");
            println!("{}", r.raw);
            match mach.versions() {
                Ok(v) => println!("core: {}\nmodel: {} (${:02X})\nrom: {}", v.core, v.model, v.model_id, v.rom),
                Err(e) => println!("versions: {e}"),
            }
            let mode = mach.detect_mode(Duration::from_secs(3))?;
            println!("mode: {mode:?}");
        }
        Cmd::Peek { addr } => {
            let a = hx(&addr)?;
            println!("${a:07X} = ${:02X}", mach.mon.peek(a)?);
        }
        Cmd::Poke { addr, values } => {
            let a = hx(&addr)?;
            let v: Vec<u8> = values.iter().map(|s| hx(s).map(|x| x as u8)).collect::<Result<_, _>>()?;
            mach.mon.set_bytes(a, &v)?;
        }
        Cmd::Dump { addr, len } => {
            let a = hx(&addr)?;
            let n = parse_num(&len).map_err(anyhow::Error::msg)? as usize;
            let d = mach.mon.read_memory(a, n)?;
            print!("{}", hexdump(a, &d));
        }
        Cmd::Fill { start, end, value } => {
            mach.mon.fill_memory(hx(&start)?, hx(&end)?, hx(&value)? as u8)?;
        }
        Cmd::Load { file, addr } => {
            let (path, a) = match (addr, file.rsplit_once('@')) {
                (Some(a), _) => (file.clone(), hx(&a)?),
                (None, Some((f, a))) => (f.to_string(), hx(a)?),
                _ => bail!("give an address as FILE@ADDR or --addr"),
            };
            let data = std::fs::read(&path).with_context(|| path.clone())?;
            mach.inject(a, &data)?;
            println!("loaded {} bytes at ${a:07X}", data.len());
        }
        Cmd::Save { start, end, file, prg, no_pause } => {
            let (s, e) = (hx(&start)?, hx(&end)?);
            if !no_pause && e - s > 4096 {
                eprintln!("halting the CPU for the {} KB read (use --no-pause to read while running)", (e - s) / 1024);
            }
            let d = if no_pause { mach.mon.read_memory(s, (e - s) as usize)? } else { mach.save_memory(s, e)? };
            let mut f = std::fs::File::create(&file)?;
            if prg {
                f.write_all(&(s as u16).to_le_bytes())?;
            }
            f.write_all(&d)?;
            println!("saved {} bytes from ${s:07X} to {file}", d.len());
        }
        Cmd::Prg { file, run, binary, jump, halt } => {
            let prg = Prg::parse(&std::fs::read(&file).with_context(|| file.clone())?)?;
            if let Some(j) = jump {
                let e = mach.load_and_jump(&prg, Some(hx(&j)? as u16))?;
                println!("loaded at ${:04X}, jumped to ${e:04X}", prg.load_addr);
            } else {
                let a = mach.load_prg(&prg, binary, run && !halt)?;
                println!("loaded {} bytes at ${a:04X}{}", prg.data.len(), if run { ", running" } else { "" });
                if halt {
                    mach.mon.stop_cpu()?;
                }
            }
        }
        Cmd::Regs => {
            let r = mach.mon.registers()?;
            println!("{}", r.raw);
        }
        Cmd::Stop => {
            mach.mon.stop_cpu()?;
            println!("{}", mach.mon.registers()?);
        }
        Cmd::Go { addr } => {
            if let Some(a) = addr {
                mach.mon.set_pc(hx(&a)? as u16)?;
            }
            mach.mon.start_cpu()?;
        }
        Cmd::Step { count, no_irq } => {
            if no_irq {
                mach.mon.set_irqs(false)?;
            }
            for _ in 0..count {
                let r = mach.mon.step()?;
                println!("{}", r.raw.lines().last().unwrap_or(""));
            }
        }
        Cmd::Frames { count, fast } => {
            if fast {
                mach.mon.xemu_sleepless(true)?;
            }
            let r = mach.mon.xemu_frames(count);
            if fast {
                mach.mon.xemu_sleepless(false)?;
            }
            println!("{}", r?.raw);
        }
        Cmd::Joy { port, inputs } => {
            let mut bits = 0u8;
            for i in &inputs {
                bits |= match i.to_ascii_lowercase().as_str() {
                    "up" | "u" => 1,
                    "down" | "d" => 2,
                    "left" | "l" => 4,
                    "right" | "r" => 8,
                    "fire" | "f" | "button" => 16,
                    "none" | "release" => 0,
                    other => bail!("unknown joystick input {other:?} (up, down, left, right, fire, none)"),
                };
            }
            mach.mon.xemu_joystick(port, bits)?;
        }
        Cmd::Speed { mode } => match mode.as_str() {
            "fast" => mach.mon.xemu_sleepless(true)?,
            "normal" => mach.mon.xemu_sleepless(false)?,
            _ => bail!("speed: fast or normal"),
        },
        Cmd::Break { addr, no_wait, timeout } => {
            if addr == "clear" {
                mach.mon.set_breakpoint(None)?;
                return Ok(());
            }
            let pc = hx(&addr)? as u16;
            mach.mon.set_breakpoint(Some(pc))?;
            if !no_wait {
                eprintln!("waiting for PC=${pc:04X}...");
                let r = mach.mon.wait_for_break(timeout.map(Duration::from_secs))?;
                println!("{}", r.raw);
            }
        }
        Cmd::Watch { addr, no_wait, timeout } => {
            if addr == "clear" {
                mach.mon.set_watchpoint(None)?;
                return Ok(());
            }
            let a = hx(&addr)?;
            mach.mon.set_watchpoint(Some(a))?;
            if !no_wait {
                eprintln!("waiting for a write to ${a:07X}...");
                let r = mach.mon.wait_for_break(timeout.map(Duration::from_secs))?;
                println!("{}", r.raw);
            }
        }
        Cmd::Dis { addr, pages, local } => {
            let mut a = hx(&addr)?;
            if local || mach.mon.xemu || !syms.is_empty() {
                let mem = mach.mon.read_memory(a, 48 * pages)?;
                let wide = a >= 0x10000 && (a & 0xfff0000) != 0x7770000;
                for i in mega65::disasm::disassemble(a, &mem) {
                    for n in syms.names_at(i.addr & 0xffff) {
                        println!("{n}:");
                    }
                    println!("{}", i.format_with(wide, Some(syms)));
                }
                return Ok(());
            }
            for _ in 0..pages {
                let t = mach.mon.disassemble(a, true)?;
                println!("{t}");
                // Advance past the last instruction shown.
                if let Some(last) = t.lines().rev().find(|l| l.len() > 9) {
                    if let Ok(la) = u32::from_str_radix(last[1..9].trim(), 16) {
                        let n = last[9..].split_whitespace().take_while(|t| t.len() == 2 && u8::from_str_radix(t, 16).is_ok()).count();
                        a = la + n.max(1) as u32;
                    }
                }
            }
        }
        Cmd::Profile { seconds, bucket, top } => {
            let mut hist: std::collections::HashMap<u32, u32> = Default::default();
            let mut raw_pcs: std::collections::HashMap<u16, u32> = Default::default();
            let start = std::time::Instant::now();
            let mut n = 0u32;
            mach.mon.sync()?;
            while start.elapsed() < Duration::from_secs(seconds) {
                let r = mach.mon.registers_fast()?;
                *hist.entry(r.pc as u32 / bucket.max(1) * bucket.max(1)).or_default() += 1;
                *raw_pcs.entry(r.pc).or_default() += 1;
                n += 1;
            }
            let mut v: Vec<_> = hist.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1));
            println!("{n} samples in {seconds}s ({} / s), {} distinct PCs", n / seconds.max(1) as u32, raw_pcs.len());
            println!(" share   samples  address");
            let mut shown = 0u32;
            for (a, c) in v.iter().take(top) {
                let lab = syms.label(*a, 0x400).map(|l| format!("  {l}")).unwrap_or_default();
                println!("{:5.1}%  {:8}  ${:04X}-${:04X}{lab}", *c as f64 * 100.0 / n as f64, c, a, a + bucket.max(1) - 1);
                shown += c;
            }
            println!("{:5.1}%  {:8}  (everything else)", (n - shown) as f64 * 100.0 / n as f64, n - shown);
        }
        Cmd::Sample { addr, seconds } => {
            let a = hx(&addr)?;
            let start = std::time::Instant::now();
            let (mut n, mut changes) = (0u32, 0u32);
            let mut last: Option<u8> = None;
            let mut seen = std::collections::BTreeSet::new();
            let mut sec_changes = 0u32;
            let mut sec_start = std::time::Instant::now();
            mach.mon.sync()?;
            while start.elapsed() < Duration::from_secs(seconds) {
                let v = mach.mon.peek_fast(a)?;
                if last.map(|l| l != v).unwrap_or(false) {
                    changes += 1;
                    sec_changes += 1;
                }
                if sec_start.elapsed() >= Duration::from_secs(1) {
                    println!("t={:4}s  {} changes/s", start.elapsed().as_secs(), sec_changes);
                    sec_changes = 0;
                    sec_start = std::time::Instant::now();
                }
                seen.insert(v);
                last = Some(v);
                n += 1;
            }
            let secs = start.elapsed().as_secs_f64();
            println!("${a:07X}: {n} samples ({:.0}/s), {changes} changes ({:.1}/s), {} distinct values", n as f64 / secs, changes as f64 / secs, seen.len());
        }
        Cmd::FpsProfile { addr, seconds, threshold, bucket, top } => {
            let a = hx(&addr)?;
            let b = bucket.max(1);
            let mut normal: std::collections::HashMap<u32, u32> = Default::default();
            let mut dip: std::collections::HashMap<u32, u32> = Default::default();
            let (mut nn, mut nd, mut dip_secs) = (0u32, 0u32, 0u32);
            let start = std::time::Instant::now();
            mach.mon.sync()?;
            while start.elapsed() < Duration::from_secs(seconds) {
                let t0 = std::time::Instant::now();
                let mut changes = 0u32;
                let mut last = None;
                while t0.elapsed() < Duration::from_millis(700) {
                    let v = mach.mon.peek_fast(a)?;
                    if last.map(|l| l != v).unwrap_or(false) {
                        changes += 1;
                    }
                    last = Some(v);
                }
                // Scale the 700 ms count to a per-second rate.
                let rate = changes * 10 / 7;
                let mut pcs = Vec::new();
                let t1 = std::time::Instant::now();
                while t1.elapsed() < Duration::from_millis(300) {
                    pcs.push(mach.mon.registers_fast()?.pc as u32 / b * b);
                }
                let is_dip = rate < threshold;
                let hist = if is_dip { &mut dip } else { &mut normal };
                for pc in &pcs {
                    *hist.entry(*pc).or_default() += 1;
                }
                if is_dip {
                    nd += pcs.len() as u32;
                    dip_secs += 1;
                } else {
                    nn += pcs.len() as u32;
                }
                println!("t={:4}s  {:3}/s {}", start.elapsed().as_secs(), rate, if is_dip { "DIP" } else { "" });
            }
            let report = |name: &str, h: &std::collections::HashMap<u32, u32>, n: u32| {
                let mut v: Vec<_> = h.iter().collect();
                v.sort_by(|x, y| y.1.cmp(x.1));
                println!("\n== {name}: {n} samples");
                for (addr, c) in v.iter().take(top) {
                    println!("{:5.1}%  {:6}  ${:04X}-${:04X}", **c as f64 * 100.0 / n.max(1) as f64, c, *addr, *addr + b - 1);
                }
            };
            println!("\n{dip_secs} dip seconds (rate < {threshold}/s)");
            report("normal frames", &normal, nn);
            report("dip frames", &dip, nd);
        }
        Cmd::FindFlag { start, end, passes } => {
            let (s, e) = (hx(&start)?, hx(&end)?);
            eprintln!("scanning ${s:07X}-${e:07X} ({passes} passes)...");
            let found = mega65::probe::find_frame_flags(&mut mach.mon, s, e, passes, 100, 5.0, 130.0, |done, total| {
                if std::io::stderr().is_terminal() {
                    eprint!("\r{done}/{total}   ");
                }
            })?;
            eprintln!();
            if found.is_empty() {
                println!("no frame-like bytes found (is the program animating?)");
            }
            for c in found.iter().take(30) {
                println!("{}", c.describe());
            }
        }
        Cmd::Search { steps, start, end, word, frames } => {
            let (s, e) = (hx(&start)?, hx(&end)?);
            if e <= s {
                bail!("end must be after start");
            }
            let mut search = mega65::memsearch::Search::new(vec![(s, (e - s) as usize)], if word { 2 } else { 1 });
            fn print_hit(h: &mega65::memsearch::Hit, width: u8) {
                if width == 2 {
                    println!("  ${:07X}  {:5} (${:04X})   was {:5} (${:04X})", h.addr, h.value, h.value, h.prev, h.prev);
                } else {
                    println!("  ${:07X}  {:3} (${:02X})   was {:3} (${:02X})", h.addr, h.value, h.value, h.prev, h.prev);
                }
            }
            // One line of input: a filter or a command. Returns false to quit.
            let run_step = |mach: &mut Machine, search: &mut mega65::memsearch::Search, line: &str| -> anyhow::Result<bool> {
                let line = line.trim();
                let lower = line.to_ascii_lowercase();
                match lower.as_str() {
                    "" => return Ok(true),
                    "q" | "quit" | "exit" => return Ok(false),
                    "reset" | "new" => {
                        search.reset();
                        println!("search cleared; the next filter starts a new one");
                        return Ok(true);
                    }
                    "history" | "h" => {
                        for (i, s) in search.history.iter().enumerate() {
                            println!("{:2}. {s}", i + 1);
                        }
                        return Ok(true);
                    }
                    l if l == "list" || l.starts_with("list ") => {
                        let n: usize = l[4..].trim().parse().unwrap_or(40);
                        for h in search.hits().iter().take(n) {
                            print_hit(h, search.width);
                        }
                        if search.count() > n {
                            println!("  ... {} more", search.count() - n);
                        }
                        return Ok(true);
                    }
                    _ => {}
                }
                let f = match mega65::memsearch::Filter::parse(line) {
                    Ok(f) => f,
                    Err(e) => {
                        println!("{e}  (try: 5, =5, !=5, ?, +, -, +3, -3, =, !, list, history, reset, quit)");
                        return Ok(true);
                    }
                };
                let term = std::io::stderr().is_terminal();
                let n = search.step(&mut mach.mon, f, &mut |done, total| {
                    if term && total > 0x2000 {
                        eprint!("\r{:3}%  ", done * 100 / total.max(1));
                    }
                })?;
                if term {
                    eprint!("\r      \r");
                }
                println!("{}: {n} address{} match", f.describe(), if n == 1 { "" } else { "es" });
                if n <= 20 {
                    for h in search.hits() {
                        print_hit(h, search.width);
                    }
                }
                Ok(true)
            };
            for st in &steps {
                if let Some(n) = frames {
                    if search.started() {
                        mach.mon.xemu_frames(n)?;
                    }
                }
                if !run_step(&mut mach, &mut search, st)? {
                    return Ok(());
                }
            }
            let interactive = std::io::stdin().is_terminal();
            if interactive {
                println!(
                    "searching ${s:07X}-${e:07X} as {}s. Type a value to start (or ? for unknown), then play and type +, -, =, ! to narrow; list, reset, quit.",
                    if word { "word" } else { "byte" }
                );
            }
            let stdin = std::io::stdin();
            loop {
                if interactive {
                    print!("search> ");
                    std::io::stdout().flush()?;
                }
                let mut line = String::new();
                if stdin.read_line(&mut line)? == 0 || !run_step(&mut mach, &mut search, &line)? {
                    break;
                }
            }
        }
        Cmd::DmaList { addr, file: None, f018a, .. } => {
            let a = hx(&addr)?;
            let bytes = mach.mon.read_memory(a, 512)?;
            print!("{}", mega65::dma::decode(&bytes, !f018a).describe(a));
        }
        Cmd::Reset => {
            mach.reset()?;
            println!("reset");
        }
        Cmd::Raw { line } => {
            println!("{}", mach.mon.raw(&line.join(" "))?);
        }
        Cmd::Monitor => monitor_repl(&mut mach.mon)?,
        Cmd::Screenshot { png, plain } => {
            let vs = mach.mon.with_cpu_paused(VideoState::capture)?;
            if plain || !std::io::stdout().is_terminal() && png.is_none() {
                print!("{}", vs.to_text());
            } else {
                print!("{}", vs.to_ansi());
            }
            if let Some(p) = png {
                if mach.mon.xemu_ext {
                    // Xemu's own renderer: exact pixels, one frame of latency.
                    let abs = mach.mon.xemu_screenshot(std::path::Path::new(&p))?;
                    println!("wrote {} (Xemu's frame)", abs.display());
                } else {
                    let mut f = std::fs::File::create(&p)?;
                    vs.to_png(&mut mach.mon, &mut f)?;
                    println!("wrote {p} ({}x{}, {} mode)", 720, vs.height(), if vs.pal { "PAL" } else { "NTSC" });
                }
            }
        }
        Cmd::Type { text, ret, buffer } => {
            if buffer {
                mach.stuff_keybuffer(&format!("{text}{}", if ret { "\r" } else { "" }))?;
            } else {
                mach.type_text(&text, ret)?;
            }
        }
        Cmd::Go64 => mach.go64()?,
        Cmd::Pal => mach.set_video(true)?,
        Cmd::Ntsc => mach.set_video(false)?,
        Cmd::Scanlines { state } => {
            match state.as_deref() {
                None => {}
                Some("on") => mach.set_scanlines(true)?,
                Some("off") => mach.set_scanlines(false)?,
                Some(o) => anyhow::bail!("scanlines: say on or off, not {o}"),
            }
            println!("scanlines {}", if mach.scanlines()? { "on" } else { "off" });
        }
        Cmd::Hyppo => print!("{}", mach.hyppo_status()?.text),
        Cmd::Bootslot { slot } => {
            let v = parse_num(&slot).map_err(anyhow::Error::msg)?;
            mach.reconfigure_from_flash(v)?;
            println!("reconfiguring FPGA from {}", if v < 8 { format!("slot {v}") } else { format!("${v:08X}") });
        }
        Cmd::Vf011 { d81 } => {
            let mut vf = mega65::vf011::VirtualF011::open(&d81)?;
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let s2 = stop.clone();
            let _ = ctrlc_handler(move || s2.store(true, std::sync::atomic::Ordering::SeqCst));
            eprintln!("restarting the MEGA65 with the virtual drive attached");
            mega65::vf011::VirtualF011::start(&mut mach)?;
            let r = vf.serve(&mut mach.mon, || stop.load(std::sync::atomic::Ordering::SeqCst));
            eprintln!("restarting the MEGA65 with the SD card's drive again");
            mega65::vf011::VirtualF011::stop(&mut mach)?;
            println!("{} reads, {} writes", vf.reads, vf.writes);
            r?;
        }
        Cmd::Basic(BasicCmd::Send { file, opts, type_in, save, run }) => {
            let src = mega65::basic::decode_source(&std::fs::read(&file).with_context(|| file.clone())?);
            let send = mega65::basic::SendOptions {
                method: if type_in { mega65::basic::Method::Type } else { mega65::basic::Method::Direct },
                save_as: save,
                run,
            };
            let mut last = "";
            let r = mach.send_basic(&src, &opts.options(false), &send, &mut |p| {
                if p.stage != last {
                    eprintln!("{}...", p.stage);
                    last = p.stage;
                }
            })?;
            r.warnings.iter().for_each(|w| eprintln!("{file}: {w}"));
            for (n, pc, m) in &r.differences {
                eprintln!("line {n} differs:\n  PC:     {pc}\n  MEGA65: {m}");
            }
            println!("{}", r.summary());
            if !r.verified {
                bail!("the program on the MEGA65 is not what was sent");
            }
        }
        Cmd::Basic(BasicCmd::List { file: None, mixed_case }) => {
            let (s, e) = mach.basic_range()?;
            let mem = mach.mon.read_memory(s as u32, (e.saturating_sub(s)).max(2) as usize)?;
            list_basic(&mem, s, mixed_case)?;
        }
        Cmd::Ports | Cmd::Sd(_) | Cmd::Basic(_) | Cmd::Jtag(_) | Cmd::Live(_) | Cmd::DisasmFile { .. } | Cmd::DmaList { file: Some(_), .. } => unreachable!(),
    }
    Ok(())
}

fn ctrlc_handler(f: impl Fn() + Send + 'static) -> std::io::Result<()> {
    // Minimal Ctrl-C hook without a signal crate: poll stdin for 'q' in a thread
    // isn't reliable, so install a SIGINT handler via libc-free std: not possible.
    // Fall back to a background thread that watches for Enter.
    std::thread::spawn(move || {
        let mut b = [0u8; 1];
        let _ = std::io::stdin().read(&mut b);
        f();
    });
    Ok(())
}

fn monitor_repl(mon: &mut Monitor) -> anyhow::Result<()> {
    println!("MEGA65 serial monitor on {}. Type commands; `quit` to exit.", mon.describe());
    let stdin = std::io::stdin();
    loop {
        print!(". ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        if stdin.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line == "quit" || line == "exit" {
            break;
        }
        match mon.raw(line) {
            Ok(t) => println!("{t}"),
            Err(e) => println!("error: {e}"),
        }
        // Show anything unsolicited (breakpoints etc).
        let extra = mon.read_quiet(Duration::from_millis(10), Duration::from_millis(50))?;
        if !extra.is_empty() {
            print!("{}", String::from_utf8_lossy(&extra));
        }
    }
    Ok(())
}

fn sd_cmd(cli: &Cli, args: &SdArgs) -> anyhow::Result<()> {
    if args.eth || args.eth_addr.is_some() || args.eth_if.is_some() {
        return sd_eth(args);
    }
    let mon = connect(cli)?;
    let mut mach = Machine::new(mon);
    if args.direct {
        let dev = DirectSd::new(&mut mach.mon);
        let mut fs = Fat32::open(dev)?;
        let r = sd_run(&mut fs, &args.cmd);
        fs.close()?;
        r
    } else {
        let mut dev = HelperSd::start(&mut mach, args.force).map_err(|e| match e {
            mega65::Error::Other(ref m) if m == mega65::sdcard::PROGRAM_LOADED => anyhow::anyhow!("{m} (use --force to replace it)"),
            e => e.into(),
        })?;
        if let Some(name) = args.cmd.is_mount() {
            dev.mount_d81(name)?;
            println!("asked the Hypervisor to mount {name}");
            if !args.keep {
                dev.quit()?;
            }
            return Ok(());
        }
        let mut fs = Fat32::open(dev)?;
        let r = if let SdCmd::VerifyMultiwrite { path } = &args.cmd { verify_multiwrite(&mut fs, path) } else { sd_run(&mut fs, &args.cmd) };
        fs.close()?;
        if !args.keep {
            fs.cache.dev.quit()?;
        }
        r
    }
}

/// Where `--keep` remembers a helper left running over Ethernet.
fn eth_session_file() -> std::path::PathBuf {
    std::env::temp_dir().join("m65rs-eth-helper")
}

fn sd_eth(args: &SdArgs) -> anyhow::Result<()> {
    use mega65::ethernet::{self, EthOptions, EthSd};
    if args.direct {
        bail!("--direct and --eth don't mix");
    }
    let iface = match &args.eth_if {
        Some(n) => Some(ethernet::interface_index(n).with_context(|| format!("unknown network interface '{n}'"))?),
        None => None,
    };
    let wanted = match &args.eth_addr {
        Some(a) => Some(ethernet::parse_peer(a)?),
        None => None,
    };
    // A helper that an earlier `--keep` left running?
    let saved = std::fs::read_to_string(eth_session_file()).ok().and_then(|s| {
        let mut it = s.split_whitespace();
        let peer = ethernet::parse_peer(it.next()?).ok()?;
        let counter = u8::from_str_radix(it.next()?, 16).ok()?;
        Some((peer, counter))
    });
    let _ = std::fs::remove_file(eth_session_file());
    let mut attached = None;
    if let Some((peer, counter)) = saved {
        if wanted.map_or(true, |w| w.ip() == peer.ip()) {
            let mut o = EthOptions::for_peer(peer);
            o.window = args.eth_window;
            if let Ok(d) = EthSd::attach(&o, counter) {
                eprintln!("using the SD helper still running on {peer}");
                attached = Some((d, peer));
            }
        }
    }
    let (mut dev, peer) = match attached {
        Some(x) => x,
        None => {
            let peer = match wanted {
                Some(p) => p,
                None => {
                    eprintln!("looking for a MEGA65 on the network (press SHIFT+£ on it if its power light isn't blinking)...");
                    ethernet::discover(Duration::from_secs(5), iface)?
                }
            };
            let mut o = EthOptions::for_peer(peer);
            o.window = args.eth_window;
            o.light_check = args.eth_light_check;
            eprintln!(
                "found {peer}; starting the SD helper{} (this resets the MEGA65)",
                if o.light_check { " with the light write check" } else { "" }
            );
            (EthSd::start(&o)?, peer)
        }
    };
    let st = dev.stats();
    eprintln!("connected: model ${:02X}, {} requests in flight", st.model, st.window);
    let t0 = std::time::Instant::now();
    let result = if let Some(name) = args.cmd.is_mount() {
        dev.mount(name).map(|_| println!("asked the Hypervisor to mount {name}")).map_err(anyhow::Error::from)
    } else if let SdCmd::VerifyMultiwrite { .. } = &args.cmd {
        Err(anyhow::anyhow!("verify-multiwrite needs the serial helper (run without --eth)"))
    } else {
        let mut fs = Fat32::open(dev)?;
        let r = sd_run(&mut fs, &args.cmd);
        let c = fs.close();
        dev = fs.cache.dev;
        r.and(c.map_err(anyhow::Error::from))
    };
    let st = dev.stats();
    eprintln!("{:.1} s over Ethernet ({} resends, round trip {:.1} ms)", t0.elapsed().as_secs_f64(), st.retransmits, st.srtt_ms);
    if args.keep && result.is_ok() {
        let addr = format!("{}%{}", peer.ip(), peer.scope_id());
        let _ = std::fs::write(eth_session_file(), format!("{addr} {:02x}\n", dev.counter()));
    } else {
        dev.quit().context("stopping the SD helper")?;
    }
    result
}

fn progress_bar(done: u64, total: u64) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(u64::MAX);
    if total == 0 || !std::io::stderr().is_terminal() {
        return;
    }
    let pct = done * 100 / total;
    let last = LAST.load(Ordering::Relaxed);
    if pct != last && (pct % 5 == 0 || done >= total) {
        LAST.store(pct, Ordering::Relaxed);
        eprint!("\r{pct:3}% {done}/{total} bytes");
        if done >= total {
            eprintln!();
        }
    }
}

fn sd_run<D: BlockDevice>(fs: &mut Fat32<D>, cmd: &SdCmd) -> anyhow::Result<()> {
    match cmd {
        SdCmd::Dir { path, all } => {
            let entries = fs.list(path.as_deref(), *all)?;
            let (mut nd, mut nf) = (0, 0);
            for e in &entries {
                if e.is_dir() {
                    nd += 1;
                    println!("       <DIR> | {} | {:<12} | {}", e.mtime, e.short_name, e.name);
                } else {
                    nf += 1;
                    println!("{:>12} | {} | {:<12} | {}", e.size, e.mtime, e.short_name, e.name);
                }
            }
            println!("{nd} Dir(s), {nf} File(s)");
        }
        SdCmd::Get { remote, local } => {
            let data = fs.read_file(remote, progress_bar)?;
            let local = local.clone().unwrap_or_else(|| remote.rsplit('/').next().unwrap().to_string());
            std::fs::write(&local, &data)?;
            println!("got {} bytes -> {local}", data.len());
        }
        SdCmd::Put { local, remote, contiguous, fragmented } => {
            let data = std::fs::read(local).with_context(|| local.clone())?;
            let remote = remote.clone().unwrap_or_else(|| std::path::Path::new(local).file_name().unwrap().to_string_lossy().into_owned());
            let alloc = match (contiguous, fragmented) {
                (true, _) => Allocation::Contiguous,
                (_, true) => Allocation::Any,
                _ => Allocation::for_name(&remote),
            };
            fs.write_file_with(&remote, &data, alloc, progress_bar)?;
            let e = fs.lookup(&remote)?.context("file missing after upload")?;
            let runs = cluster_runs(&fs.chain(e.cluster)?);
            println!("put {} bytes -> {remote} ({})", data.len(), describe_runs(&runs));
        }
        SdCmd::Del { path, recursive } => fs.delete(path, *recursive)?,
        SdCmd::Mkdir { path } => fs.mkdir(path)?,
        SdCmd::Rename { from, to } => fs.rename(from, to)?,
        SdCmd::Df { scan } => {
            let (free, total, bpc) = fs.df(*scan)?;
            println!("{} MB free of {} MB ({free}/{total} clusters of {bpc} bytes)", free * bpc >> 20, total * bpc >> 20);
        }
        SdCmd::Info => {
            for (i, p) in fs.partitions.iter().enumerate() {
                println!("partition {i}: type ${:02x} start {} size {} sectors", p.kind, p.start, p.size);
            }
            println!("FAT32 at sector {}: {} sectors/cluster, {} sectors/FAT, root cluster {}", fs.part_start, fs.spc, fs.spf, fs.root_cluster);
        }
        SdCmd::Sector { number } => {
            let n = parse_num(number).map_err(anyhow::Error::msg)?;
            print!("{}", hexdump(0, &fs.read_sector(n)?));
        }
        SdCmd::Mount { .. } => bail!("mount needs the helper (run without --direct)"),
        SdCmd::VerifyMultiwrite { .. } => bail!("verify-multiwrite needs the helper (run without --direct)"),
        SdCmd::Clusters { path } => {
            let e = fs.lookup(path)?.context("root has no cluster chain")?;
            let chain = fs.chain(e.cluster)?;
            println!("{} clusters: {:?}", chain.len(), chain);
            println!("{}", describe_runs(&cluster_runs(&chain)));
        }
    }
    Ok(())
}

/// Split a cluster chain into runs of consecutive clusters: (first, length).
fn cluster_runs(chain: &[u32]) -> Vec<(u32, usize)> {
    let mut runs: Vec<(u32, usize)> = Vec::new();
    for &c in chain {
        match runs.last_mut() {
            Some((first, len)) if *first + *len as u32 == c => *len += 1,
            _ => runs.push((c, 1)),
        }
    }
    runs
}

fn describe_runs(runs: &[(u32, usize)]) -> String {
    match runs {
        [] => "no clusters".into(),
        [(first, len)] => format!("contiguous: {len} clusters from {first}"),
        _ => format!("fragmented into {} runs", runs.len()),
    }
}

impl SdCmd {
    fn is_mount(&self) -> Option<&str> {
        match self {
            SdCmd::Mount { name } => Some(name),
            _ => None,
        }
    }
}

/// Rewrite up to 32 consecutive sectors of `path` with their own data using the
/// multi-sector path, then read the run plus two sectors either side back and
/// compare with what was there before. Identical data in, so nothing can be
/// lost; a misdirected write would change a neighbour or shift the run.
fn verify_multiwrite(fs: &mut Fat32<HelperSd<'_>>, path: &str) -> anyhow::Result<()> {
    let e = fs.lookup(path)?.context("file not found")?;
    let chain = fs.chain(e.cluster)?;
    let spc = fs.spc as usize;
    // Longest run of consecutive clusters.
    let (mut best, mut best_len, mut i) = (0usize, 0usize, 0usize);
    while i < chain.len() {
        let mut j = i;
        while j + 1 < chain.len() && chain[j + 1] == chain[j] + 1 {
            j += 1;
        }
        if j - i + 1 > best_len {
            best = i;
            best_len = j - i + 1;
        }
        i = j + 1;
    }
    let run_sectors = (best_len * spc).min(32);
    anyhow::ensure!(run_sectors >= 4, "file has no run of 4+ consecutive sectors");
    let first = fs.cluster_sector(chain[best]);
    let lo = first - 2;
    let total = run_sectors + 4;
    println!("run: {run_sectors} sectors from {first}; checking sectors {lo}..{}", lo + total as u32 - 1);
    let before = fs.cache.dev.read_sectors(lo, total)?;
    let data = before[2 * 512..(2 + run_sectors) * 512].to_vec();
    let t = std::time::Instant::now();
    fs.cache.dev.write_run_now(first, &data)?;
    println!("multi-sector write of {run_sectors} sectors took {:?}", t.elapsed());
    let after = fs.cache.dev.read_sectors(lo, total)?;
    if before == after {
        println!("OK: run and neighbours identical after the multi-sector write");
        Ok(())
    } else {
        let diff: Vec<usize> = (0..total).filter(|k| before[k * 512..(k + 1) * 512] != after[k * 512..(k + 1) * 512]).collect();
        bail!("MISMATCH in sectors {:?} (offsets from {lo}); use M65_SD_SINGLE_WRITES=1", diff)
    }
}

fn jtag_cmd(args: &JtagArgs) -> anyhow::Result<()> {
    match &args.cmd {
        JtagCmd::List => {
            for d in mega65::jtag::mpsse::list_devices()? {
                println!("{d}");
            }
        }
        JtagCmd::Idcode => {
            let mut j = Jtag::open(args.adapter.as_deref())?;
            let id = j.idcode()?;
            println!("IDCODE {id:08X}: {} (adapter {})", part_name(id), j.m.info);
        }
        JtagCmd::Bitinfo { file } => {
            let bs = Bitstream::parse(&std::fs::read(file)?)?;
            println!("design: {}\npart: {}\nbuilt: {} {}\npayload: {} bytes", bs.design, bs.part, bs.date, bs.time, bs.payload.len());
            if let Some(id) = bs.idcode {
                println!("idcode: {id:08X} ({})", part_name(id));
            }
        }
        JtagCmd::Bit { file, desync } => {
            let bs = Bitstream::parse(&std::fs::read(file)?)?;
            println!("{}: {} for {} ({} bytes)", file, bs.design, bs.part, bs.payload.len());
            let mut j = Jtag::open(args.adapter.as_deref())?;
            let rep = j.program(&bs, *desync, &mut |d, t| progress_bar(d as u64, t as u64))?;
            println!("FPGA {:08X} configured; STAT {:08X} BOOTSTS {:08X}", rep.idcode, rep.stat, rep.bootsts);
        }
    }
    Ok(())
}
