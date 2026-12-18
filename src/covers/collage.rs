use crate::picture::Picture;

pub(crate) const WIDTH: usize = 1000;
pub(crate) const HEIGHT: usize = 1500;
pub(crate) const CELLS: usize = 4;
pub(crate) const QUALITY: u8 = 88;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cell {
    pub(crate) poster: usize,
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

pub(crate) fn cells(posters: usize) -> Vec<Cell> {
    let order: &[usize] = match posters {
        0 => return Vec::new(),
        1 => {
            return vec![Cell {
                poster: 0,
                x: 0,
                y: 0,
                width: WIDTH,
                height: HEIGHT,
            }];
        }
        2 => &[0, 1, 1, 0],
        3 => &[0, 1, 2, 0],
        _ => &[0, 1, 2, 3],
    };
    order
        .iter()
        .enumerate()
        .map(|(at, &poster)| Cell {
            poster,
            x: at % 2 * WIDTH / 2,
            y: at / 2 * HEIGHT / 2,
            width: WIDTH / 2,
            height: HEIGHT / 2,
        })
        .collect()
}

pub(crate) fn poster_size(posters: usize) -> (usize, usize) {
    cells(posters)
        .first()
        .map_or((WIDTH / 2, HEIGHT / 2), |cell| (cell.width, cell.height))
}

pub(crate) fn compose(posters: &[Picture]) -> Option<Picture> {
    let cells = cells(posters.len());
    if cells.is_empty() {
        return None;
    }
    let mut canvas = Picture::blank(WIDTH, HEIGHT);
    for cell in cells {
        canvas.paste(
            &posters[cell.poster].cover(cell.width, cell.height),
            cell.x,
            cell.y,
        );
    }
    Some(canvas)
}
