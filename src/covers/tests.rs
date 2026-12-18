use std::collections::BTreeSet;

use jiff::civil::date;
use jiff::tz::TimeZone;

use super::collage::{self, Cell, HEIGHT, WIDTH};
use super::{Shown, choose, description, season_text, week};
use crate::model::{CollectionId, ItemId};
use crate::picture::Picture;
use crate::seasons::Season;

fn solid(width: usize, height: usize, rgb: [u8; 3]) -> Picture {
    let pixels = rgb.repeat(width * height);
    Picture::from_rgb(width, height, pixels).expect("picture")
}

fn close(found: [u8; 3], wanted: [u8; 3]) -> bool {
    found
        .iter()
        .zip(wanted)
        .all(|(found, wanted)| found.abs_diff(wanted) <= 12)
}

#[test]
fn collage_cells_tile_the_canvas() {
    assert!(collage::cells(0).is_empty());
    assert_eq!(
        collage::cells(1),
        [Cell {
            poster: 0,
            x: 0,
            y: 0,
            width: WIDTH,
            height: HEIGHT,
        }]
    );
    for (count, order) in [
        (2, [0, 1, 1, 0]),
        (3, [0, 1, 2, 0]),
        (4, [0, 1, 2, 3]),
        (9, [0, 1, 2, 3]),
    ] {
        let cells = collage::cells(count);
        let posters: Vec<usize> = cells.iter().map(|cell| cell.poster).collect();
        assert_eq!(posters, order, "{count} posters");
        let corners: BTreeSet<(usize, usize)> = cells.iter().map(|cell| (cell.x, cell.y)).collect();
        assert_eq!(
            corners,
            [(0, 0), (500, 0), (0, 750), (500, 750)].into(),
            "{count} posters"
        );
        assert!(
            cells
                .iter()
                .all(|cell| (cell.width, cell.height) == (500, 750))
        );
    }
    assert_eq!(collage::poster_size(1), (WIDTH, HEIGHT));
    assert_eq!(collage::poster_size(3), (500, 750));

    let red = [200, 30, 30];
    let green = [30, 200, 30];
    let blue = [30, 30, 200];
    let white = [240, 240, 240];
    let mut square = solid(750, 750, [0, 0, 0]);
    square.paste(&solid(500, 750, green), 125, 0);
    let posters = [
        solid(500, 750, red),
        square,
        solid(200, 300, blue),
        solid(1000, 1500, white),
    ];
    let canvas = collage::compose(&posters).expect("collage");
    assert_eq!((canvas.width(), canvas.height()), (WIDTH, HEIGHT));
    let jpeg = canvas.encode_jpeg(collage::QUALITY).expect("encode");
    let decoded = Picture::decode_jpeg(&jpeg).expect("decode");
    assert_eq!((decoded.width(), decoded.height()), (WIDTH, HEIGHT));
    for (x, y, wanted) in [
        (250, 375, red),
        (750, 375, green),
        (515, 10, green),
        (990, 730, green),
        (250, 1125, blue),
        (750, 1125, white),
    ] {
        let found = decoded.pixel(x, y);
        assert!(
            close(found, wanted),
            "({x}, {y}) is {found:?}, expected {wanted:?}"
        );
    }
    let single = collage::compose(&posters[2..3]).expect("single poster");
    assert!(close(single.pixel(500, 750), blue));
    assert!(collage::compose(&[]).is_none());
}

#[test]
fn members_are_chosen_by_week_and_always_alike() {
    let collection = CollectionId::new(ItemId::parse(&format!("{:032x}", 0xc0ffee)).expect("id"));
    let members: Vec<Shown> = (1..=12u32)
        .map(|n| Shown {
            id: ItemId::parse(&format!("{n:032x}")).expect("id"),
            tag: format!("tag{n}"),
        })
        .collect();
    let chosen = choose(&members, collection, "2026-W51");
    assert_eq!(chosen.len(), 4);
    assert!(chosen.iter().all(|shown| members.contains(shown)));
    let mut shuffled = members.clone();
    shuffled.reverse();
    shuffled.rotate_left(5);
    assert_eq!(choose(&shuffled, collection, "2026-W51"), chosen);
    let weeks: BTreeSet<Vec<ItemId>> = (1..=8)
        .map(|n| {
            choose(&members, collection, &format!("2027-W{n:02}"))
                .iter()
                .map(|shown| shown.id)
                .collect()
        })
        .collect();
    assert!(weeks.len() > 4, "the choice barely rotates: {weeks:?}");
    assert_eq!(choose(&members[..2], collection, "2026-W51").len(), 2);
    assert!(choose(&[], collection, "2026-W51").is_empty());

    let rome = TimeZone::get("Europe/Rome").expect("zone");
    let at = |day: jiff::civil::Date| day.to_zoned_datetime(rome.clone()).expect("zoned");
    assert_eq!(week(&at(date(2026, 12, 18))), "2026-W51");
    assert_eq!(week(&at(date(2027, 1, 1))), "2026-W53");
    assert_eq!(week(&at(date(2027, 1, 4))), "2027-W01");
}

#[test]
fn descriptions_replace_only_what_vetrina_wrote() {
    let wanted = "Christmas picks from your library.";
    assert_eq!(description("", None, wanted, false), Some(wanted));
    assert_eq!(description("  ", Some("old"), wanted, false), Some(wanted));
    assert_eq!(description(wanted, None, wanted, false), None);
    assert_eq!(
        description("old text", Some("old text"), wanted, false),
        Some(wanted)
    );
    assert_eq!(
        description("Written by hand.", Some("old text"), wanted, false),
        None
    );
    assert_eq!(description("Written by hand.", None, wanted, false), None);
    assert_eq!(
        description("A TMDb collection.", None, wanted, true),
        Some(wanted)
    );
    assert_eq!(
        description("old blurb", Some("old blurb"), "", false),
        Some("")
    );
    assert_eq!(description("Written by hand.", None, "", false), None);
    assert_eq!(description("", None, "", false), None);

    let christmas: Season =
        toml::from_str("key = \"christmas\"\nname = \" Christmas \"\nwindow = \"12-01..01-06\"")
            .expect("season");
    assert_eq!(
        season_text(&christmas, date(2026, 12, 18)),
        "Christmas picks from your library, on from 1 December to 6 January."
    );
    let easter: Season = toml::from_str(
        "key = \"easter\"\nname = \"Easter\"\nwindow = \"easter-7..easter+1\"\noverview = \" Eggs, bunnies and spring. \"",
    )
    .expect("season");
    assert_eq!(
        season_text(&easter, date(2027, 3, 25)),
        "Eggs, bunnies and spring."
    );
    let undated: Season = toml::from_str("key = \"any\"\nname = \"Any\"").expect("season");
    assert_eq!(
        season_text(&undated, date(2027, 3, 25)),
        "Any picks from your library."
    );
}
