//! Shows a real program on a hidden desktop and measures what the user would feel.
//!
//! `measure FOLDER WIDTH HEIGHT SCALE [--type LEFT TOP RIGHT BOTTOM] PROGRAM [ARGUMENT..]`
//!
//! Starts the program and keeps its picture in `FOLDER`. With `--type` it also clicks into the text
//! field with these edges (logical pixels), types 100 keys and measures how long each takes to be
//! seen there, what everything costs while nothing happens, and whether 20 fast changes of the size
//! end in a right picture. Give it a home of its own and a private D-Bus.
#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() {
    linux::main().await;
}

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use hidden_desktop::{Config, HELPER_FLAG, Helper, Program, Session};
    use surface::{Button, Event, Frame, Input, Modifiers, Size};
    use tokio::sync::mpsc::Receiver;
    use tokio::time::timeout;

    const KEYS: usize = 100;
    const TEXT: &str = "the quick brown fox jumps over the lazy dog ";
    /// A caret is narrower than this, a letter with the caret behind it is not.
    const CARET: u32 = 4;
    const LIMIT: Duration = Duration::from_secs(60);

    pub async fn main() {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().is_some_and(|arg| arg == HELPER_FLAG) {
            hidden_desktop::run_child();
        }
        let folder = args.remove(0);
        let mut number = || args.remove(0).parse::<f32>().expect("a number");
        let size = Size {
            width: number() as u32,
            height: number() as u32,
            scale: number(),
        };
        let field = (args[0] == "--type").then(|| {
            args.remove(0);
            [0; 4].map(|_| args.remove(0).parse::<f32>().expect("a number") * size.scale)
        });
        let path = args.remove(0);
        let name = Path::new(&path).file_name().expect("a program");
        let name = format!("{}-{}", name.display(), size.scale);
        let begin = Instant::now();
        let config = Config {
            helper: Helper::ThisProgram,
            program: Program {
                path: path.into(),
                args: args.into_iter().map(Into::into).collect(),
                env: std::env::vars_os().collect(),
            },
            size,
        };
        let (session, mut events) = Session::start(config).await.expect("it starts");
        println!("{name}: started after {:?}", begin.elapsed());
        let mut last = next(&mut events, LIMIT).await.expect("a picture");
        println!("{name}: first picture after {:?}", begin.elapsed());
        last = rest(&mut events, last).await;
        println!("{name}: at rest after {:?}", begin.elapsed());
        session.send(Input::Focused);
        last = rest(&mut events, last).await;
        save(&last, &format!("{folder}/{name}.png"));

        let program = session.program_pid();
        let helper = parent(program);
        println!("{name}: helper draws with {}", nodes(helper));
        println!("{name}: program draws with {}", nodes(program));
        if let Some(field) = field {
            last = keys(&session, &mut events, last, field, &name).await;
            save(&last, &format!("{folder}/{name}-typed.png"));
            idle(&mut events, helper, program, &name).await;
            sizes(&session, &mut events, size, &format!("{folder}/{name}")).await;
        }
        for (who, pid) in [("helper", helper), ("program", program)] {
            println!("{name}: {who} uses {} MB", memory(pid));
        }
        session.ask_to_close();
        let end = timeout(Duration::from_secs(15), async {
            loop {
                match events.recv().await {
                    Some(Event::Gone(ended)) => break Some(ended),
                    Some(_) => {}
                    None => break None,
                }
            }
        });
        match end.await {
            Ok(ended) => println!("{name}: ended as {ended:?}"),
            Err(_) => {
                println!("{name}: does not close when asked; it is ended by force");
                // SAFETY: the program this one has started, which has not been waited for.
                unsafe { libc::kill(program as i32, libc::SIGKILL) };
            }
        }
    }

    /// The next picture, if one comes in time.
    async fn next(events: &mut Receiver<Event>, longest: Duration) -> Option<Frame> {
        timeout(longest, async {
            loop {
                match events.recv().await.expect("it goes on") {
                    Event::Frame(frame) => break frame,
                    Event::Gone(ended) => panic!("it ended: {ended:?}"),
                    _ => {}
                }
            }
        })
        .await
        .ok()
    }

    /// Waits until nothing but a caret has moved for two seconds, and gives the newest picture.
    async fn rest(events: &mut Receiver<Event>, mut last: Frame) -> Frame {
        let mut quiet = Instant::now();
        while quiet.elapsed() < Duration::from_secs(2) {
            if let Some(frame) = next(events, Duration::from_millis(200)).await {
                if changed(&last, &frame, whole(&frame)) > CARET {
                    quiet = Instant::now();
                }
                last = frame;
            }
        }
        last
    }

    fn whole(frame: &Frame) -> [f32; 4] {
        [0., 0., frame.width as f32, frame.height as f32]
    }

    /// How wide the part is that differs, within these edges (physical pixels).
    fn changed(old: &Frame, new: &Frame, [left, top, right, bottom]: [f32; 4]) -> u32 {
        if (old.width, old.height) != (new.width, new.height) {
            return u32::MAX;
        }
        let (mut from, mut to) = (u32::MAX, 0);
        for y in top as u32..(bottom as u32).min(new.height) {
            let row = |frame: &Frame| {
                let at = |x: f32| ((y * new.width + (x as u32).min(new.width)) * 4) as usize;
                frame.bgra[at(left)..at(right)].to_vec()
            };
            let (old, new) = (row(old), row(new));
            if old != new {
                let pixels = old.chunks(4).zip(new.chunks(4)).enumerate();
                for (x, _) in pixels.filter(|(_, (old, new))| old != new) {
                    from = from.min(x as u32);
                    to = to.max(x as u32 + 1);
                }
            }
        }
        to.saturating_sub(from)
    }

    async fn keys(
        session: &Session,
        events: &mut Receiver<Event>,
        mut last: Frame,
        field: [f32; 4],
        name: &str,
    ) -> Frame {
        let scale = last.scale;
        let modifiers = Modifiers::default();
        let (x, y) = (
            (field[0] + field[2]) / 2. / scale,
            (field[1] + field[3]) / 2. / scale,
        );
        session.send(Input::Move { x, y, modifiers });
        for down in [true, false] {
            session.send(Input::Button {
                x,
                y,
                button: Button::Left,
                down,
                modifiers,
            });
        }
        last = rest(events, last).await;
        let mut times = Vec::new();
        let mut pictured = Instant::now();
        let (mut missed, mut late, mut slow) = (0, 0, Vec::new());
        for (count, letter) in TEXT.chars().cycle().take(KEYS).enumerate() {
            // Not in step with anything: people are not either.
            let pause = Duration::from_millis(90 + (count as u64 * 37) % 71);
            let until = Instant::now() + pause;
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                if let Some(frame) = next(events, left).await {
                    // One that comes this late could be taken for the next key's.
                    late += u32::from(count > 0 && changed(&last, &frame, field) > CARET);
                    last = frame;
                    pictured = Instant::now();
                }
            }
            let quiet = pictured.elapsed();
            let sent = Instant::now();
            let key = |down| Input::Key {
                name: letter.to_string(),
                modifiers,
                down,
            };
            session.send(key(true));
            session.send(Input::Text(letter.to_string()));
            session.send(key(false));
            let (mut seen, mut before) = (None, Vec::new());
            while seen.is_none() && sent.elapsed() < Duration::from_secs(1) {
                let Some(frame) = next(events, Duration::from_secs(1)).await else {
                    break;
                };
                // The blinking of the caret is not the key's picture.
                if changed(&last, &frame, field) > CARET {
                    seen = Some(sent.elapsed());
                } else {
                    before.push(sent.elapsed().as_millis());
                }
                last = frame;
            }
            match seen {
                Some(time) => {
                    times.push(time);
                    if time > Duration::from_millis(20) {
                        slow.push((count, time, before, quiet));
                    }
                }
                None => missed += 1,
            }
        }
        times.sort();
        let at = |part: f64| times[((times.len() - 1) as f64 * part).round() as usize];
        println!(
            "{name}: key to picture: median {:?}, p95 {:?}, worst {:?}; {} seen, {missed} never, \
             {late} changes after a key's picture",
            at(0.5),
            at(0.95),
            at(1.),
            times.len(),
        );
        println!(
            "{name}: over 20 ms (key, time, when other pictures came before it, in ms): {slow:?}"
        );
        // The field shows the last key: what comes later changes nothing but the caret there.
        let after = last.clone();
        let mut later = 0;
        let end = Instant::now() + Duration::from_secs(1);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            if let Some(frame) = next(events, left).await {
                later = later.max(changed(&after, &frame, field));
                last = frame;
            }
        }
        let same = later <= CARET;
        println!("{name}: a second later the field is the same: {same} ({later} px differ)");
        last
    }

    async fn idle(events: &mut Receiver<Event>, helper: u32, program: u32, name: &str) {
        let end = Instant::now() + Duration::from_secs(3);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            next(events, left).await;
        }
        let who = [helper, program, std::process::id()];
        let (begin, before) = (Instant::now(), who.map(cpu));
        let end = begin + Duration::from_secs(10);
        let mut pictures = 0;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            pictures += u32::from(next(events, left).await.is_some());
        }
        let past = begin.elapsed().as_secs_f64();
        let after = who.map(cpu);
        let part = |index: usize| (after[index] - before[index]) / past * 100.;
        println!(
            "{name}: at rest with a caret: helper {:.1} %, program {:.1} %, Teams' side {:.1} % of a \
             core, {pictures} pictures in 10 s",
            part(0),
            part(1),
            part(2),
        );
    }

    async fn sizes(session: &Session, events: &mut Receiver<Event>, size: Size, file: &str) {
        let mut last = Size { ..size };
        for step in 1..=20 {
            last = Size {
                width: size.width - step * 23,
                height: size.height - step * 11,
                ..size
            };
            session.resize(last);
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
        let begin = Instant::now();
        let mut frame = loop {
            let frame = next(events, LIMIT).await.expect("the last size");
            if (frame.width, frame.height) == (last.width, last.height) {
                break frame;
            }
        };
        println!("{file}: the last size after {:?}", begin.elapsed());
        frame = rest(events, frame).await;
        save(&frame, &format!("{file}-resized.png"));
    }

    fn save(frame: &Frame, path: &str) {
        let file = fs::File::create(path).expect("a file");
        let mut encoder = png::Encoder::new(file, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgb);
        let pixels = frame.bgra.chunks(4);
        let rgb: Vec<u8> = pixels.flat_map(|p| [p[2], p[1], p[0]]).collect();
        let mut writer = encoder.write_header().expect("a picture");
        writer.write_image_data(&rgb).expect("a picture");
    }

    fn stat(pid: u32) -> Vec<String> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).expect("it runs");
        let (_, rest) = stat.rsplit_once(')').expect("a name");
        rest.split_whitespace().map(str::to_owned).collect()
    }

    fn parent(pid: u32) -> u32 {
        stat(pid)[1].parse().expect("a process")
    }

    /// The seconds it has worked.
    fn cpu(pid: u32) -> f64 {
        let stat = stat(pid);
        let ticks: f64 = stat[11..=12]
            .iter()
            .map(|t| t.parse::<f64>().unwrap())
            .sum();
        // SAFETY: a question about the system.
        ticks / unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64
    }

    /// Its share of what it uses together with others.
    fn memory(pid: u32) -> u64 {
        let text = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).unwrap_or_default();
        let line = text.lines().find_map(|line| line.strip_prefix("Pss:"));
        let kilobytes = line.and_then(|line| line.trim().strip_suffix(" kB")?.parse::<u64>().ok());
        kilobytes.unwrap_or(0) / 1024
    }

    /// The devices for graphics it has open.
    fn nodes(pid: u32) -> String {
        let open = fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten();
        let open = open.filter_map(|fd| fs::read_link(fd.ok()?.path()).ok());
        let nodes: BTreeSet<String> = open
            .map(|path| path.display().to_string())
            .filter(|path| path.starts_with("/dev/dri") || path.starts_with("/dev/nvidia"))
            .collect();
        nodes.into_iter().collect::<Vec<_>>().join(" ")
    }
}
