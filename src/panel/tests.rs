use super::*;
use crate::demo::Demo;
use crate::state::{Recording, Source};

const T0: Duration = Duration::from_millis(100);

fn snap() -> Snapshot {
    let mut s = Demo::new().snapshot().clone();
    s.audio_inputs = vec!["DJI".into(), "Jack".into()];
    let set = s.settings.as_mut().unwrap();
    (set.audio_device, set.ltc_device, set.ltc_channel) = (Some("DJI".into()), Some("Jack".into()), Some(1));
    s
}

fn recording(take: u32) -> Snapshot {
    let mut s = snap();
    s.recording = Some(Recording { take, started: Instant::now(), holes: false });
    s
}

fn mid(r: Rect) -> (i32, i32) {
    (r.x + r.w / 2, r.y + r.h / 2)
}

fn tap(ui: &mut Ui, s: &Snapshot, r: Rect, now: Instant) -> Option<Command> {
    assert_eq!(ui.touch(Event::Down(mid(r)), s, false, now), None, "nothing happens before release");
    ui.touch(Event::Up(mid(r)), s, false, now + T0)
}

#[test]
fn a_tap_starts_and_only_a_hold_stops() {
    let (mut ui, now) = (Ui::new(true), Instant::now());
    assert_eq!(tap(&mut ui, &snap(), REC, now), Some(Command::StartRecord));
    let rec = recording(4);
    assert_eq!(tap(&mut ui, &rec, REC, now), None, "a tap never stops");
    ui.touch(Event::Down(mid(REC)), &rec, false, now);
    assert_eq!(ui.tick(&rec, false, now + HOLD / 2), None);
    assert_eq!(ui.tick(&rec, false, now + HOLD), Some(Command::StopRecord { take: 4 }));
    // Still holding: once is enough, and letting go starts nothing.
    assert_eq!(ui.tick(&rec, false, now + HOLD * 2), None);
    assert_eq!(ui.touch(Event::Up(mid(REC)), &snap(), false, now + HOLD * 2), None);
}

#[test]
fn a_press_belongs_to_the_state_it_began_in() {
    let (mut ui, now) = (Ui::new(true), Instant::now());
    // Someone else starts a take while the finger is on REC.
    ui.touch(Event::Down(mid(REC)), &snap(), false, now);
    assert_eq!(ui.tick(&recording(4), false, now + HOLD), None);
    assert_eq!(ui.touch(Event::Up(mid(REC)), &recording(4), false, now + HOLD), None);
    // Another take than the one on the screen when the hold began.
    ui.touch(Event::Down(mid(REC)), &recording(4), false, now);
    assert_eq!(ui.tick(&recording(5), false, now + HOLD), None);
}

#[test]
fn sliding_off_cancels() {
    let (mut ui, now) = (Ui::new(true), Instant::now());
    ui.touch(Event::Down(mid(REC)), &snap(), false, now);
    ui.touch(Event::Move((240, 100)), &snap(), false, now);
    assert_eq!(ui.touch(Event::Up((240, 100)), &snap(), false, now), None);
    let rec = recording(1);
    ui.touch(Event::Down(mid(REC)), &rec, false, now);
    ui.touch(Event::Move((240, 100)), &rec, false, now);
    assert_eq!(ui.tick(&rec, false, now + HOLD), None);
}

#[test]
fn nothing_can_be_done_on_old_data() {
    let (mut ui, now) = (Ui::new(true), Instant::now());
    for s in [snap(), recording(2)] {
        for r in [REC, MARK, SETUP] {
            ui.touch(Event::Down(mid(r)), &s, true, now);
            assert_eq!(ui.tick(&s, true, now + HOLD), None);
            assert_eq!(ui.touch(Event::Up(mid(r)), &s, true, now + HOLD), None);
        }
    }
    assert!(matches!(ui.page, Page::Main));
}

#[test]
fn the_info_page_tells_how_to_reach_the_recorder() {
    let (mut ui, now, s) = (Ui::new(true), Instant::now(), snap());
    tap(&mut ui, &s, SETUP, now);
    tap(&mut ui, &s, SAVE, now); // more
    tap(&mut ui, &s, row_rect(2), now);
    assert!(matches!(ui.page, Page::Info));
    let web = |info: &Info, at: &str| {
        let rows = info_rows(info, Some(&WebAt { addr: at.parse().unwrap(), pin: "2468".into() }), &s);
        assert!(rows.len() <= 8 && rows.contains(&("Web GUI PIN".into(), "2468".into())));
        rows.into_iter().find(|r| r.0 == "Web GUI").unwrap().1
    };
    let mut info = Info::default();
    assert_eq!(info_rows(&info, None, &s)[0].1, "no network");
    assert_eq!(web(&info, "0.0.0.0:8080"), "port 8080");
    for (name, last) in [("end1", 9), ("wlan0", 10), ("usb0", 11)] {
        info.nets.push((name.into(), [192, 168, 1, last].into()));
    }
    assert_eq!(web(&info, "0.0.0.0:8080"), "http://192.168.1.9:8080");
    assert_eq!(web(&info, "127.0.0.1:8080"), "on this machine only");
    tap(&mut ui, &s, BACK, now);
    assert!(matches!(ui.page, Page::Menu(0)));
}

#[test]
fn only_a_hold_switches_the_machine_off() {
    let (mut ui, now, s) = (Ui::new(true), Instant::now(), snap());
    let open = |ui: &mut Ui| {
        ui.page = Page::Main;
        tap(ui, &s, SETUP, now);
        tap(ui, &s, SAVE, now); // more
        tap(ui, &s, row_rect(3), now);
        assert!(matches!(ui.page, Page::Off));
    };
    open(&mut ui);
    tap(&mut ui, &s, OFF, now);
    assert_eq!(ui.power, Power::On, "a tap does not");
    // A take that starts meanwhile, from another screen, goes first.
    ui.touch(Event::Down(mid(OFF)), &s, false, now);
    ui.tick(&recording(1), false, now + HOLD);
    assert_eq!(ui.power, Power::On);
    open(&mut ui);
    ui.touch(Event::Down(mid(OFF)), &s, false, now);
    ui.tick(&s, false, now + HOLD / 2);
    assert_eq!(ui.power, Power::On);
    ui.tick(&s, false, now + HOLD);
    assert_eq!(ui.power, Power::OffAsked);
}

#[test]
fn the_timecode_goes_before_the_meters() {
    let (mut ui, now) = (Ui::new(true), Instant::now() + T0);
    let timecode = 59..59 + Canvas::timecode_h(442) as usize;
    assert!(ui.rows_later(now).is_empty(), "the first picture is whole");
    let later = ui.rows_later(now + FRAME);
    assert!(later.start >= timecode.end && later.end <= REC.y as usize && !later.is_empty());
    assert!(ui.rows_later(now + METERS).is_empty(), "the meters get their turn");
    // A page that opens is drawn at once.
    ui.rows_later(now + METERS + FRAME);
    ui.page = Page::Menu(0);
    assert!(ui.rows_later(now + METERS + FRAME).is_empty());
}

#[test]
fn a_take_brings_the_main_screen_back() {
    let (mut ui, now) = (Ui::new(true), Instant::now());
    assert_eq!(tap(&mut ui, &snap(), SETUP, now), Some(Command::ListDevices));
    assert!(matches!(ui.page, Page::Menu(0)));
    ui.tick(&recording(1), false, now + T0);
    assert!(matches!(ui.page, Page::Main));
    assert_eq!(tap(&mut ui, &recording(1), SETUP, now), None, "no setup during a take");
    assert!(matches!(ui.page, Page::Main));
    // And so does leaving it alone.
    tap(&mut ui, &snap(), SETUP, now);
    ui.tick(&snap(), false, now + IDLE + T0);
    assert!(matches!(ui.page, Page::Main));
}

#[test]
fn settings_are_chosen_from_a_list() {
    let (mut ui, now, s) = (Ui::new(true), Instant::now(), snap());
    tap(&mut ui, &s, SETUP, now);
    let to_rate = |ui: &mut Ui| {
        tap(ui, &s, SAVE, now); // more
        tap(ui, &s, row_rect(0), now)
    };
    to_rate(&mut ui);
    let rates = choices(Item::Rate, &s);
    assert!(rates.len() > ROWS as usize && rates[2].current);
    tap(&mut ui, &s, SAVE, now); // more
    let Some(Command::Configure(new)) = tap(&mut ui, &s, row_rect(0), now) else { panic!("no change") };
    assert_eq!(new.fps, RATES[ROWS as usize]);
    // The current choice again changes nothing.
    to_rate(&mut ui);
    assert!(matches!(ui.page, Page::Pick(Item::Rate, 0)));
    assert_eq!(tap(&mut ui, &s, row_rect(2), now), None);
}

#[test]
fn the_microphones_are_set_from_the_menu() {
    let (mut ui, now, mut s) = (Ui::new(true), Instant::now(), snap());
    tap(&mut ui, &s, SETUP, now);
    tap(&mut ui, &s, row_rect(3), now);
    assert!(matches!(ui.page, Page::Pick(Item::LowCut, 0)));
    let on = Command::SetDji { setting: "low-cut".into(), value: "on".into(), tx: None };
    assert_eq!(tap(&mut ui, &s, row_rect(1), now), Some(on));
    tap(&mut ui, &s, row_rect(3), now);
    assert_eq!(tap(&mut ui, &s, row_rect(0), now), None, "off already");
    // Without a receiver there is nothing to set.
    s.dji.settings.clear();
    assert!(!menu(&s).contains(&Item::LowCut) && !menu(&s).contains(&Item::NoiseCancel));
}

#[test]
fn changing_one_input_leaves_the_other() {
    let s = snap();
    let set = |i, item| choose(item, i, &s).unwrap();
    // Record from the port LTC is on: one input for both.
    let new = set(2, Item::Record);
    assert_eq!((new.audio_device.as_deref(), new.ltc_device, new.ltc_channel), (Some("Jack"), None, Some(1)));
    // And away from it again: LTC stays on the jack.
    let mut both = s.clone();
    both.settings = Some(set(2, Item::Record));
    let new = choose(Item::Record, 1, &both).unwrap();
    assert_eq!((new.audio_device.as_deref(), new.ltc_device.as_deref()), (Some("DJI"), Some("Jack")));
    let new = set(0, Item::Ltc);
    assert_eq!((new.audio_device.as_deref(), new.ltc_device, new.ltc_channel), (Some("DJI"), None, None));
    assert_eq!(set(0, Item::Record).audio_device, None);
    assert!(set(1, Item::Ble).ble && !set(0, Item::Ble).ble);
    assert!(choose(Item::Record, 9, &s).is_none());
}

#[test]
fn scene_and_take() {
    let (mut ui, now, s) = (Ui::new(true), Instant::now(), snap());
    tap(&mut ui, &s, SETUP, now);
    tap(&mut ui, &s, row_rect(0), now);
    let key = |c| keys().find(|k| k.1 == c).unwrap().0;
    for c in ['.', '1', '2', 'B', '<', 'A'] {
        tap(&mut ui, &s, key(c), now);
    }
    let slate = |scene: &str, take| Some(Command::SetSlate { scene: Some(scene.into()), take });
    assert_eq!(tap(&mut ui, &s, SAVE, now), slate("12A", None));
    tap(&mut ui, &s, TAKE_MORE, now);
    let cmd = tap(&mut ui, &s, SAVE, now);
    assert_eq!(cmd, slate("12A", Some(s.next_take + 1)));
    ui.answered(&cmd.unwrap(), Err("was recorded today already".into()), now);
    assert!(matches!(ui.page, Page::Slate { .. }) && ui.note.is_some(), "a refusal keeps what was typed");
}

#[test]
fn buttons_do_not_overlap_and_stay_on_the_screen() {
    let (mut ui, s) = (Ui::new(true), snap());
    let pages = [
        Page::Main,
        Page::Menu(0),
        Page::Menu(6),
        Page::Info,
        Page::Off,
        Page::Pick(Item::Rate, 0),
        Page::Pick(Item::Rate, 6),
        Page::Slate { scene: String::new(), take: None },
    ];
    for page in pages {
        ui.page = page;
        let all = ui.buttons(&s, false);
        for (i, (a, b)) in all.iter().enumerate() {
            assert!(a.x >= 0 && a.y >= 0 && a.x + a.w <= W && a.y + a.h <= H, "{b:?} off the screen");
            for (c, d) in &all[i + 1..] {
                let apart = a.x + a.w <= c.x || c.x + c.w <= a.x || a.y + a.h <= c.y || c.y + c.h <= a.y;
                assert!(apart, "{b:?} over {d:?}");
            }
        }
    }
}

#[test]
fn finger_ignores_noise_and_short_dropouts() {
    let (mut f, now) = (Finger::default(), Instant::now());
    let on = |x| Raw { down: true, x, y: 50 };
    let gone = Raw::default();
    // One stray sample is no touch.
    assert!(f.feed(&[on(900), gone], now).is_empty());
    assert!(f.feed(&[], now + RELEASE).is_empty());
    assert_eq!(f.feed(&[on(10), on(900), on(12)], now + RELEASE * 2), [Event::Down((12, 50))]);
    // A dropout shorter than RELEASE does not end the press.
    assert!(f.feed(&[gone], now + RELEASE * 3).is_empty());
    assert!(matches!(f.feed(&[on(11)], now + RELEASE * 3 + T0 / 4)[..], [Event::Move(_)]));
    f.feed(&[gone], now + RELEASE * 5);
    assert!(matches!(f.feed(&[], now + RELEASE * 6)[..], [Event::Up(_)]));
}

#[test]
fn calibration_finds_swapped_and_mirrored_axes() {
    // The controller's X runs up the screen, its Y to the left.
    let raw = |(x, y): (i32, i32)| (3900 - y * 11, 3800 - x * 7);
    let c = Calibration::solve(&TARGETS.map(raw)).unwrap();
    for p in [(0, 0), (240, 160), (479, 319)] {
        let (x, y) = c.apply(raw(p));
        assert!((x - p.0).abs() <= 1 && (y - p.1).abs() <= 1, "{p:?} became {x},{y}");
    }
    let mut missed = TARGETS.map(raw);
    missed[2] = missed[0];
    assert!(Calibration::solve(&missed).is_none(), "a missed target is noticed");
    assert!(Calibration::solve(&[(5, 5); 4]).is_none());
    let text = toml::to_string(&c).unwrap();
    assert_eq!(toml::from_str::<Calibration>(&text).unwrap(), c);
}

#[test]
fn an_uncalibrated_screen_only_calibrates() {
    let (mut ui, now) = (Ui::new(false), Instant::now());
    assert_eq!(tap(&mut ui, &snap(), REC, now), None);
    assert!(ui.calibrating().is_some());
    ui.calibration_done(false, now);
    assert!(ui.calibrating().is_some(), "again");
    ui.calibration_done(true, now);
    assert_eq!(tap(&mut ui, &snap(), REC, now), Some(Command::StartRecord));
}

#[test]
fn alerts_only_when_something_is_wrong() {
    let mut s = snap();
    assert!(alerts(&s).is_empty(), "{:?}", alerts(&s).iter().map(|a| &a.text).collect::<Vec<_>>());
    s.audio_in.open = false;
    s.dji.tx[0].battery_pct = Some(16);
    let mut ui = Ui::new(true);
    assert_eq!(ui.alerts(&s).len(), 2);
    let now = Instant::now();
    tap(&mut ui, &s, ALERT, now); // on to the battery
    tap(&mut ui, &s, ALERT, now); // seen
    let left = ui.alerts(&s);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].text, "No audio input", "what is still wrong cannot be put away");
}

/// Every page as a picture: `WILDTRACK_PICTURES=<folder> cargo test
/// panel_pictures -- --ignored` writes PPM files.
#[test]
#[ignore]
fn panel_pictures() {
    let dir = PathBuf::from(std::env::var("WILDTRACK_PICTURES").expect("set WILDTRACK_PICTURES"));
    let now = Instant::now();
    let mut c = Canvas::new(W, H);
    let mut s = snap();
    let set = s.settings.as_mut().unwrap();
    set.labels.inputs.insert("DJI".into(), "DJI Wireless USBC".into());
    set.labels.inputs.insert("Jack".into(), "Baseboard Audio Jack".into());
    set.scene = Some("12A".into());
    for (i, ch) in s.channels.iter_mut().enumerate() {
        ch.short = crate::live::short_name(i, ["DJI Mic Mini", "DJI Mic Mini 2", "LTC"][i]);
        (ch.rms_db, ch.peak_db, ch.peak_hold_db) =
            [(-24.0, -15.0, -9.0), (-10.0, -4.0, -2.0), (-20.0, -18.0, -18.0)][i];
    }
    s.channels[1].clipped = true;
    let mut rec = s.clone();
    rec.recording = Some(Recording { take: 3, started: now - Duration::from_secs(754), holes: false });
    let mut bad = s.clone();
    bad.audio_in.open = false;
    (bad.ltc.lock, bad.ble.lock) = (TcLock::NoSignal, TcLock::NoSignal);
    let mut show = |name: &str, ui: &Ui, s: &Snapshot, stale: bool| {
        ui.draw(&mut c, s, stale, now);
        let mut out = format!("P6 {W} {H} 255\n").into_bytes();
        out.extend(c.px.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
        std::fs::write(dir.join(format!("{name}.ppm")), out).unwrap();
    };
    for (name, done) in [("boot1", 0.1), ("boot2", 0.7)] {
        let mut c = Canvas::new(W, H);
        splash::draw(&mut c, done);
        let mut out = format!("P6 {W} {H} 255\n").into_bytes();
        out.extend(c.px.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
        std::fs::write(dir.join(format!("{name}.ppm")), out).unwrap();
    }
    let mut ui = Ui::new(true);
    ui.web = Some(WebAt { addr: "0.0.0.0:8080".parse().unwrap(), pin: "2468".into() });
    ui.info = Info {
        nets: vec![("end1".into(), [192, 168, 1, 20].into())],
        cpu_pct: Some(12),
        temp_c: Some(58),
        mem_kb: Some((412_000, 7_873_884)),
        up: Some(Duration::from_secs(12_000)),
    };
    show("standby", &ui, &s, false);
    show("rec", &ui, &rec, false);
    show("alert", &ui, &bad, false);
    show("stale", &ui, &rec, true);
    ui.press = Some(Press { since: now - HOLD / 2, on: Some(Button::Rec), take: Some(3) });
    show("holding", &ui, &rec, false);
    ui.press = None;
    for (name, page) in [
        ("menu", Page::Menu(0)),
        ("menu2", Page::Menu(6)),
        ("info", Page::Info),
        ("off", Page::Off),
        ("lowcut", Page::Pick(Item::LowCut, 0)),
        ("input", Page::Pick(Item::Record, 0)),
        ("rate", Page::Pick(Item::Rate, 0)),
        ("slate", Page::Slate { scene: "12A".into(), take: None }),
        ("calibrate", Page::Calibrate(Vec::new())),
    ] {
        ui.page = page;
        show(name, &ui, &s, false);
    }
}
