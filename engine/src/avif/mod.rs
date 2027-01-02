// AVIF: the boxes of a HEIF file around one intra picture of AV1 or a grid of them, with its
// alpha, crop and orientation; of an animation this is the picture it starts with

// a function whose lanes are wider where the processor has more room for them: the same one is
// compiled a second time for AVX2
macro_rules! wide {
    ($visible:vis fn $name:ident($($argument:ident: $kind:ty),* $(,)?) $body:block) => {
        $visible fn $name($($argument: $kind),*) {
            #[inline(always)]
            fn plain($($argument: $kind),*) $body
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn wider($($argument: $kind),*) {
                    plain($($argument),*);
                }
                if std::arch::is_x86_feature_detected!("avx2") {
                    // safety: the processor has just said that it has what this needs
                    return unsafe { wider($($argument),*) };
                }
            }
            plain($($argument),*);
        }
    };
}

mod blocks;
mod coefficients;
mod color;
mod container;
mod filters;
mod frame;
mod grain;
mod headers;
mod lanes;
mod predict;
mod restoration;
mod symbols;
mod tables;
mod transform;

use crate::image::{Image, ImageError, check_dimensions};
use crate::threads::{share_out, sharers};
use color::Meaning;
use container::{Bytes, Container};
use frame::{Picture, Plane};
use std::sync::Mutex;

pub(crate) use container::is_avif;

fn error(detail: &str) -> ImageError {
    ImageError::new(format!("avif: {detail}"))
}

pub(crate) fn decode_avif(bytes: &[u8]) -> Result<Image, ImageError> {
    let container = Container::read(bytes)?;
    let number = container.primary;
    let cells = cells(&container, number)?;
    let picture = read_item(&container, number, &cells)?;
    check_description(&container, cells[0], &picture)?;
    let sequence = &picture.sequence;
    let mut meaning = Meaning {
        primaries: sequence.primaries,
        transfer: sequence.transfer,
        matrix: sequence.matrix,
        full_range: sequence.full_range,
    };
    for color in container.properties(number, b"colr") {
        if let Some(color) = color.strip_prefix(b"nclx") {
            let mut color = Bytes(color);
            meaning = Meaning {
                primaries: color.short()? as u16,
                transfer: color.short()? as u16,
                matrix: color.short()? as u16,
                full_range: color.number(1)? >> 7 == 1,
            };
        }
    }
    let crop = container.properties(number, b"clap").next();
    let (width, height) =
        (crop.and_then(|crop| cropped(crop, &picture))).unwrap_or((picture.width, picture.height));
    let mut pixels = color::convert(&picture, (width, height), meaning)
        .ok_or_else(|| error("colors no browser shows"))?;
    // alpha is an item for the whole picture, or else one for each cell of its grid
    let whole = container.alpha(number);
    let alpha = match whole {
        Some(alpha) => Some((alpha, self::cells(&container, alpha)?)),
        None => (cells
            .iter()
            .map(|&cell| container.alpha(cell))
            .collect::<Option<_>>())
        .map(|alphas| (number, alphas)),
    };
    if let Some((number, cells)) = alpha {
        let alpha = read_item(&container, number, &cells)?;
        let depth = alpha.sequence.depth;
        if (alpha.width, alpha.height, depth) != (picture.width, picture.height, sequence.depth) {
            return Err(error("alpha is unlike its picture"));
        }
        let premultiplied =
            whole.is_some_and(|alpha| container.premultiplied(container.primary, alpha));
        color::take_alpha(&mut pixels, width, &alpha, premultiplied);
    }
    let image = Image {
        width: width as u32,
        height: height as u32,
        pixels,
        levels: Default::default(),
        vector: None,
        premultiplied: false,
    };
    let turned = |kind| {
        let property = container.properties(number, kind).next()?;
        property.first().map(|&value| usize::from(value))
    };
    // in the numbers of EXIF: by quarter turns to the left, and then mirrored
    let orientations = match turned(b"imir").map(|axis| axis & 1) {
        None => [1, 8, 3, 6],
        Some(0) => [4, 5, 2, 7],
        Some(_) => [2, 7, 4, 5],
    };
    let turns = turned(b"irot").unwrap_or(0) & 3;
    Ok(crate::jpeg::orient(image, orientations[turns]))
}

// the coded pictures an item is made of
fn cells(container: &Container, number: u32) -> Result<Vec<u32>, ImageError> {
    match &container.kind(number)? {
        b"av01" => Ok(vec![number]),
        b"grid" => Ok(container.sources(number)?.to_vec()),
        _ => Err(error("an item of an unknown kind")),
    }
}

// the size of a crop, which browsers take only from the upper left corner
fn cropped(crop: &[u8], picture: &Picture) -> Option<(usize, usize)> {
    let mut crop = Bytes(crop);
    let mut fraction = || {
        Some((
            i64::from(crop.long().ok()? as i32),
            i64::from(crop.long().ok()? as i32),
        ))
    };
    let sizes = [fraction()?, fraction()?];
    let offsets = [fraction()?, fraction()?];
    let mut cropped = [picture.width, picture.height];
    for ((length, size), offset) in cropped.iter_mut().zip(sizes).zip(offsets) {
        if size.1 <= 0 || offset.1 <= 0 || size.0 <= 0 || size.0 % size.1 != 0 {
            return None;
        }
        let whole = *length as i64;
        let size = size.0 / size.1;
        // from the middle of the picture to the middle of the crop
        if size > whole || 2 * offset.0 != (size - whole) * offset.1 {
            return None;
        }
        *length = size as usize;
    }
    Some(cropped.into())
}

fn read_item(container: &Container, number: u32, cells: &[u32]) -> Result<Picture, ImageError> {
    let picture = if &container.kind(number)? == b"grid" {
        read_grid(container, number, cells)?
    } else {
        read_coded(container, number, None)?
    };
    let size = container.properties(number, b"ispe").next();
    let mut size = Bytes(size.ok_or_else(|| error("an item has no size"))?);
    size.version()?;
    if (size.long()? as usize, size.long()? as usize) != (picture.width, picture.height) {
        return Err(error("an item is not of the size it says"));
    }
    Ok(picture)
}

// pictures of one size side by side, the last ones of which can stand over the edge
fn read_grid(container: &Container, number: u32, cells: &[u32]) -> Result<Picture, ImageError> {
    const WORTH_ONE: usize = 1 << 17;
    // bytes for each pixel of a cell, more than any needs: all cells can share the same data, and
    // each of them goes through it
    const MOST: usize = 16;
    let layout = container.data(number, None)?;
    let mut layout = Bytes(&layout);
    if layout.number(1)? != 0 {
        return Err(error("a grid of an unknown version"));
    }
    let long = layout.number(1)? & 1 == 1;
    let (rows, columns) = (
        layout.number(1)? as usize + 1,
        layout.number(1)? as usize + 1,
    );
    let (width, height) = (layout.count(long)?, layout.count(long)?);
    check_dimensions(width, height)?;
    if cells.len() != rows * columns {
        return Err(error("a grid lacks cells"));
    }
    let first = read_coded(container, cells[0], None)?;
    let (wide, high) = (first.width, first.height);
    check_dimensions((wide * columns) as u32, (high * rows) as u32)?;
    let (across, down) = first.sequence.shifts(first.planes.len() - 1);
    let even = |wide: usize, high: usize| {
        wide.is_multiple_of(1 << across) && high.is_multiple_of(1 << down)
    };
    // the last cells may reach over the edge but not lie outside of it
    let fits = |length: usize, cell: usize, count: usize| {
        cell >= 64 && cell * count >= length && cell * (count - 1) < length
    };
    let (width, height) = (width as usize, height as usize);
    if !fits(width, wide, columns)
        || !fits(height, high, rows)
        || !even(wide, high)
        || !even(width, height)
    {
        return Err(error("the cells of a grid do not fit it"));
    }
    let planes: Vec<Plane> = (0..first.planes.len())
        .map(|plane| {
            let (across, down) = first.sequence.shifts(plane);
            Plane::new((wide * columns) >> across, (high * rows) >> down)
        })
        .collect();
    let put = |planes: &mut [Plane], place: usize, cell: &Picture| {
        for (number, (plane, part)) in planes.iter_mut().zip(&cell.planes).enumerate() {
            let (across, down) = cell.sequence.shifts(number);
            let (wide, high) = (wide >> across, high >> down);
            plane.put(
                part,
                (place % columns * wide, place / columns * high),
                (wide, high),
            );
        }
    };
    let most = MOST * wide * high;
    let whole = Mutex::new(Ok(planes));
    let threads = sharers(wide * high * cells.len(), WORTH_ONE).min(cells.len());
    share_out(cells.iter().enumerate(), threads, |(place, &cell)| {
        if whole.lock().unwrap().is_err() {
            return;
        }
        let cell = if place == 0 {
            None
        } else {
            Some(read_coded(container, cell, Some(most)))
        };
        let mut whole = whole.lock().unwrap();
        let Ok(planes) = &mut *whole else { return };
        match cell {
            None => put(planes, place, &first),
            Some(Ok(cell)) if cell.layout() == first.layout() => put(planes, place, &cell),
            Some(Ok(_)) => *whole = Err(error("the cells of a grid differ")),
            Some(Err(error)) => *whole = Err(error),
        }
    });
    Ok(Picture {
        planes: whole.into_inner().unwrap()?,
        width,
        height,
        sequence: first.sequence,
    })
}

fn read_coded(
    container: &Container,
    number: u32,
    most: Option<usize>,
) -> Result<Picture, ImageError> {
    if &container.kind(number)? != b"av01" {
        return Err(error("a cell is not a coded picture"));
    }
    let first = |kind| container.properties(number, kind).next();
    let point = first(b"a1op").and_then(|point| point.first());
    let layer = first(b"lsel").and_then(|layer| Bytes(layer).short().ok());
    frame::decode(
        &container.data(number, most)?,
        point.map_or(0, |&point| usize::from(point)),
        layer.filter(|&layer| layer != 0xffff),
    )
}

// browsers do not show a picture that is of another depth or layout than its item says
fn check_description(
    container: &Container,
    number: u32,
    picture: &Picture,
) -> Result<(), ImageError> {
    let sequence = &picture.sequence;
    let first = |kind| container.properties(number, kind).next();
    let config = first(b"av1C").and_then(|config| config.get(2));
    let config = config.ok_or_else(|| error("a coded picture is not described"))?;
    let (across, down) = sequence.subsampling;
    let layout = [
        sequence.depth > 8,
        sequence.depth == 12,
        sequence.mono,
        across == 1,
        down == 1,
    ];
    let layout = (layout.iter()).fold(0, |bits, &bit| bits << 1 | u8::from(bit));
    let depths = first(b"pixi").and_then(|depths| depths.get(5..));
    if config >> 2 & 31 != layout
        || (depths.unwrap_or_default().iter()).any(|&depth| u32::from(depth) != sequence.depth)
    {
        return Err(error("a coded picture is unlike its description"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::decode_base64;
    use crate::png::crc32;

    // what a file holds, its size, a checksum of its pixels as chromium draws them and the file
    const FILES: [(&str, (u32, u32), u32, &str); 7] = [
        (
            "8 bits, 4:2:0, multiplied by its alpha, turned and mirrored",
            (48, 64),
            0xff8c_7dc7,
            "AAAAIGZ0eXBhdmlmAAAAAGF2aWZtaWYxbWlhZk1BMUIAAAGmbWV0YQAAAAAAAAAhaGRscgAAAAAAAAAAcGlj\
             dAAAAAAAAAAAAAAAAAAAAAAOcGl0bQAAAAAAAQAAACxpbG9jAAAAAEQAAAIAAQAAAAEAAAHOAAABhAACAAAA\
             AQAAA1IAAAA3AAAAQGlpbmYAAAAAAAIAAAAZaW5mZQIAAAAAAQAAYXYwMW5hbWUAAAAAGWluZmUCAAAAAAIA\
             AGF2MDFuYW1lAAAAAChpcmVmAAAAAAAAAA5hdXhsAAIAAQABAAAADnByZW0AAQABAAIAAADXaXBycAAAAK9p\
             cGNvAAAAFGlzcGUAAAAAAAAAQAAAADAAAAAMYXYxQ4EADAAAAAAQcGl4aQAAAAADCAgIAAAAE2NvbHJuY2x4\
             AAEADQAGgAAAAAlpcm90AQAAAAlpbWlyAAAAAAxhdjFDgQAcAAAAAA5waXhpAAAAAAEIAAAAOGF1eEMAAAAA\
             dXJuOm1wZWc6bXBlZ0I6Y2ljcDpzeXN0ZW1zOmF1eGlsaWFyeTphbHBoYQAAAAAgaXBtYQAAAAAAAAACAAEG\
             AYIDBIWGAAIEAYcIiQAAAcNtZGF0CgYYFX+/sQgy+QIYgAshAoUPngTbzHFiisiA2wMo6mwyqmeSQOImAOP7\
             pbcKDarGv33LbMBnhcAlnk3XlHoRAarOSkRIm9eb9y/GsgeAfp7F3EolpyDjFYdOVVIQYqUVoOrsOvW4O3bw\
             0FceOlHWIx0ztt/df4fMVXsD9zVyjTxK+7ZtficRD57c/rJwxAhRfACcQw1mPH54icuYH/jH8Ov6dnS5Duv8\
             U6kXRpQcUczAQeer2OvMzMnPSA+PJURYhB0w8Rs3IgE5PL9hAdxv2/kiFMvCF8U98evxx11yWYZk4QYe9Fvf\
             Q3R3bhOh2SiBxFwWFsLqHX5DpYWYJphzFjd6MJY3icGhNc56g0vEmowt/yHmplk4fanpryqqSKxUJdUHZI8Y\
             8elOlS3Yb28ljYiwsDwIGKTzr8PYZh/4IAg/7tuxlDrviCSMJCgBEuoQUeO+n/5b5IAmtaoksmhZlLAjc+Pz\
             7dxRZI3hmRMdPtGn6Iw+qRu6cs3ghO64jO0gpcy3gAoGGBV/v7VAMi0XgAABIhz+1CHuVmPw9XztmmKgRyYa\
             XDZbQ7+Tp/P/ZY9YTdTpDCRkGdNR4UA=",
        ),
        (
            "10 bits, 4:2:2, film grain, cropped, held in idat",
            (40, 31),
            0xff50_87a0,
            "AAAAIGZ0eXBhdmlmAAAAAGF2aWZtaWYxbWlhZk1BMUIAAAM+bWV0YQAAAAAAAAAhaGRscgAAAAAAAAAAcGlj\
             dAAAAAAAAAAAAAAAAAAAAAAOcGl0bQAAAAAAAQAAACBpbG9jAQAAAEQAAAEAAQABAAAAAQAAAAAAAAIhAAAA\
             J2lpbmYAAAAAAAEAAAAZaW5mZQIAAAAAAQAAYXYwMW5hbWUAAAAAk2lwcnAAAABzaXBjbwAAABRpc3BlAAAA\
             AAAAAEIAAAAyAAAADGF2MUOBQEgAAAAAEHBpeGkAAAAAAwoKCgAAABNjb2xybmNseAABAAEAAQAAAAAoY2xh\
             cAAAACgAAAABAAAAHwAAAAH////mAAAAAv///+0AAAACAAAAGGlwbWEAAAAAAAAAAQABBQGCAwSFAAACKWlk\
             YXQKBlgZYOPcWDKWBBkAEiSUxRH+ZthX8AAAoNk5MdlycasR47IMSjTqXYqGIqbCx1rn+wCAAD/ACAAD/APh\
             IGDgIF9iH2HaYFngHaGb3y1pIV7b4jCgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg\
             ICAgICAgICAgIBIDAgEBgQCA0XasVfl4UioYfi4MDCxIpcB9p+NIodwZGirp/oM+v5v4kpJTdDaenra7OVBE\
             EttV2gnGKrg6l5VUUq9HXbwdRjboKFqRMeQDgLDnqFP9dY8wwUlSPbYOffRSTm2y9+C8ZHVVmXGemPCxLnGF\
             9lL1L48fjWjAXO3bD49miNXP/2K+UMSo87qHmVpwF/Q8MW1tdkn1pZwFO1teH5l7XybK6xDvcyXdPtbqnIru\
             7NSqKbtp6NYnSwLebTXq+t6LweiENmYr+TKrGrpCU6TySGrHrgBsekhG1F7P80UdK/vGwcehcVt3JRks3s3h\
             hueSkL2KWi4mJtRoYACX04uphZytFAC9tR+FzobEOI6c4cAqj3QICkaFOWdSqGlx0f3t+PYIlLqyL/yLdC7B\
             WI9Zy+fuBVeIJ+UkrpnhgdUzqeHoFQTxd6e+0j+EOryaONniwp8RFckyQZM0pQsutiMvgTQnuWMFUF/Pwm+W\
             +notoQfQdbUFBjl6NcLQhMElx6V5/KucY24f+WAhyhXR/jTZvxN7awlZwAAAAAhtZGF0",
        ),
        (
            "12 bits, 4:4:4, superres, both kinds of restoration",
            (72, 56),
            0x3941_cf07,
            "AAAAIGZ0eXBhdmlmAAAAAGF2aWZtaWYxbWlhZk1BMUIAAADvbWV0YQAAAAAAAAAhaGRscgAAAAAAAAAAcGlj\
             dAAAAAAAAAAAAAAAAAAAAAAQcGl0bQEAAAAAAAABAAAALGlsb2MCAAAARIAAAAABAAAAAQAAAAAAAAAAAAAB\
             FwABAAAAAAAAAdgAAAAraWluZgEAAAAAAAABAAAAG2luZmUDAAAAAAAAAQAAYXYwMW5hbWUAAAAAW2lwcnAA\
             AAA4aXBjbwAAABRpc3BlAAAAAAAAAEgAAAA4AAAADGF2MUOBQGAAAAAAEHBpeGkAAAAAAwwMDAAAABtpcG1h\
             AQAAAQAAAAEAAAABAwABgAIAAwAAAeBtZGF0CgZYGWPv/kQyzQMxkAagABQvPXjwQ5mLmR32hOA58brpGYF+\
             HYbgYua/3I8E4h2C9W7ELeXGQmG9QSOK/tzrlFTteJAnLD2rrnl58nhaS+hKcVom2EvXAPxA57BySxNagMcN\
             rYR/5e8eKacS8EbmirNoHFoie+gh71XzqtfiFMtsCJ0IdJ8LzfH6jBMEFXDyiuyWTYYTlidsTqnF1Qnsf7Vq\
             K9flloylT98ytwt2huaqGrTbdZ8VtlxtHcx+Fne4nROCWQY5Bb+oQYROe/gp5VE/D9yYLYENkF4A+Qma5ZAn\
             fuCsysAeHHN+S2iomAHMphKdcLyVjqAyeFThxOS60h8mKmnCPqWEu7NgQxgaT8735SpUM1U84A8NkqDn70gI\
             coS3Je0gf2kBgSv8UppZvvPboZCO7udJbDWWjS5PQFciwhjzDXv/PSth8g6XUZ7lsqGA1p7ZdaY7oyuq/9T2\
             MOSnGVRXGRfGt1q3zNahWJJI60B37vAmhopNBHEM6One3JBA+zP5y1YEKPDu11AgXk5QrcbrlN+W3czw+Dx7\
             V+49KhoKX5EsKsupt7oXj1k8oQyL1xG/r+XEd5eJD/YqSHbW2cSE5FC+fBM+OdY4udVfT3EwfBPQYA==",
        ),
        (
            "palettes and blocks copied within the picture",
            (320, 128),
            0x9baa_c470,
            "AAAAIGZ0eXBhdmlmAAAAAGF2aWZtaWYxbWlhZk1BMUIAAAHbbWRhdAoHGCGn/9sQgDLHA0x4At/j+m10ga1p\
             K47rz9OZep8XXMHEPC+YNL6lZfqE/5Hug7m0m+L93qtxT6bjO/fKI9excS5i+R/1JscM2cyMgkZl7wuYFd2l\
             Q6xz2Z+IA0rJWEM7XmQl2fRtCQJjIYPLVlOJ7J2d6ct9AXdiVA/0iklVSOGXkdC0wWzy2FjV08c3ydJKQYAf\
             hlGLXUh+rKvsRSCR/XlDHpJrsGWzmPSjm/p62EPdWeE7qBDwgIcS9OLpGyf2D0QIszg/mRCbhhjAuBEf7de4\
             j7C6hpRVakCD8GxUr+n9OxfdYYwjj9IJBDvnrBZTGjvuf7EkIj6upUcgNUOO8rjQFInX8AyB1GTd3N1ACT19\
             T8YLwjx5KU7BKrcvPIeL4BwgzjHmp+6qIBsKqdtD6K79UqIiNBak4u2PDnnjmsCgimYft1s6WxfVo6I1oeCD\
             KCmRjU7D2YH1PfRqFXP5rpOBKIz6Pa6xbTvigYIlA0wzpjetQGsNgd3vFQ95DBVzGvy8neLMg6D8iEEWFfE2\
             RlRcqVfvNqQ/a6fGrs6w3H33Aj9KRPKGv6U6SSf8Gl+Y8vyfuaT2qTYbQ6w6L7GUrIrj2NI5LCiWlQkqPd+S\
             Do6gAAAA+m1ldGEAAAAAAAAAIWhkbHIAAAAAAAAAAHBpY3QAAAAAAAAAAAAAAAAAAAAADnBpdG0AAAAAAAEA\
             AAAuaWxvYwAAAABEAAABAAEAAAADAAAAKAAAAJsAAADDAAAAnAAAAV8AAACcAAAAJ2lpbmYAAAAAAAEAAAAZ\
             aW5mZQIAAAAAAQAAYXYwMW5hbWUAAAAAamlwcnAAAABLaXBjbwAAABRpc3BlAAAAAAAAAUAAAACAAAAADGF2\
             MUOBAAwAAAAAEHBpeGkAAAAAAwgICAAAABNjb2xybmNseAABAA0ABoAAAAAXaXBtYQAAAAAAAAABAAEEAYID\
             BA==",
        ),
        (
            "lossless RGB",
            (16, 16),
            0xa066_7556,
            "AAAAIGZ0eXBhdmlmAAAAAGF2aWZtaWYxbWlhZk1BMUIAAADqbWV0YQAAAAAAAAAhaGRscgAAAAAAAAAAcGlj\
             dAAAAAAAAAAAAAAAAAAAAAAOcGl0bQAAAAAAAQAAAB5pbG9jAAAAAEQAAAEAAQAAAAEAAAESAAABjwAAACdp\
             aW5mAAAAAAABAAAAGWluZmUCAAAAAAEAAGF2MDFuYW1lAAAAAGppcHJwAAAAS2lwY28AAAAUaXNwZQAAAAAA\
             AAAQAAAAEAAAAAxhdjFDgSAAAAAAABBwaXhpAAAAAAMICAgAAAATY29scm5jbHgAAQANAACAAAAAF2lwbWEA\
             AAAAAAAAAQABBAGCAwQAAAGXbWRhdAoFOAz/+yQyhQMQAADQd5hTw4Kn9xjkRk59FCiHB8Fr7589U+IPfT/9\
             vjic3yphRBsU1hz4RopFNReUGKm6VWv///tDgkWfEGULTTLSCJqz9T2vbMWx/RUz4tKpr1qfwwqiZCCJI1JF\
             8k/4WZyIwsSYCbvp+9Ue4lDks6RGKUh0K/pwQrq7Nn4Q8NR3QTiQ0ZzvXyCRjpRLv46zJeE9i4nKYGHOuuWp\
             QoJQtsLh/YZ6I8u3AHlHC5CREGFVLs2mwOdoyfUSrApW2lb0g20t+6pAUpUre8IKG4H5zrjcEtD+iuOVnqDS\
             hxlME44Kegfi1mS9J9k/kX9y9Hv1dlaUL/pFo0xw1E8NBnmQ5HwlkssZJG/+q87aH/THyaBZmn9wlzYxNe0k\
             1MdvD+9rKu0FQtrNSP4B8PXcPTZuvNvdzh5LpZ2j2iTwjHYx0PbuzRXlUcvWYUR0A8voR8pP2R7eJSEmkOho\
             mYmEWDXb6Fwg3p1HkBFraoHTUV3oN7+TAFfmDjL0Tm7iCxkrPDsR6Sfb7A==",
        ),
        (
            "gray, 10 bits, four tiles, segments, quantizer matrices",
            (128, 128),
            0x848c_7cfc,
            "AAAAIGZ0eXBhdmlmAAAAAGF2aWZtaWYxbWlhZk1BMUIAAADobWV0YQAAAAAAAAAhaGRscgAAAAAAAAAAcGlj\
             dAAAAAAAAAAAAAAAAAAAAAAOcGl0bQAAAAAAAQAAAB5pbG9jAAAAAEQAAAEAAQAAAAEAAAEQAAAAygAAACdp\
             aW5mAAAAAAABAAAAGWluZmUCAAAAAAEAAGF2MDFuYW1lAAAAAGhpcHJwAAAASWlwY28AAAAUaXNwZQAAAAAA\
             AACAAAAAgAAAAAxhdjFDgQBcAAAAAA5waXhpAAAAAAEKAAAAE2NvbHJuY2x4AAEADQAGgAAAABdpcG1hAAAA\
             AAAAAAEAAQQBggMEAAAA0m1kYXQKBhgZv/9vUDK/AR8yF3+sA+QB+QCAAEDAIMAQmAhsAXcFn5AAGCgpj05l\
             4XWocFKnBo89WY++vf6fk6F46PEu0dvxy6sKhsN2rzKrRzJLl3JDaANOg3uaHYFaQEitBU+dOmSTn7fReH+O\
             w2HdR3AeWFh9mDYM3zJtdmQhAuCU8op0PCBvNZZeXxnBFeBOlNnG5o7JpD4FW2jI09DDXs62UW0ViYtlimeu\
             e5DnOc332zQ868IMCvxTNu1zDaxZ9IalF8IaTUOxJl3G",
        ),
        (
            "a grid cut off on two sides, its cells with alpha",
            (100, 90),
            0x83f1_ff7e,
            "AAAAIGZ0eXBhdmlmAAAAAGF2aWZtaWYxbWlhZk1BMUIAAAM6bWV0YQAAAAAAAAAhaGRscgAAAAAAAAAAcGlj\
             dAAAAAAAAAAAAAAAAAAAAAAOcGl0bQAAAAAAAQAAAKBpbG9jAQAAAEQAAAkAAQABAAAAAQAAAAAAAAAIAAIA\
             AAAAAAEAAANiAAAAPwADAAAAAAABAAADYgAAAD8ABAAAAAAAAQAAA2IAAAA/AAUAAAAAAAEAAANiAAAAPwAG\
             AAAAAAABAAADoQAAACMABwAAAAAAAQAAA6EAAAAjAAgAAAAAAAEAAAOhAAAAIwAJAAAAAAABAAADoQAAACMA\
             AADvaWluZgAAAAAACQAAABlpbmZlAgAAAAABAABncmlkbmFtZQAAAAAZaW5mZQIAAAAAAgAAYXYwMW5hbWUA\
             AAAAGWluZmUCAAAAAAMAAGF2MDFuYW1lAAAAABlpbmZlAgAAAAAEAABhdjAxbmFtZQAAAAAZaW5mZQIAAAAA\
             BQAAYXYwMW5hbWUAAAAAGWluZmUCAAAAAAYAAGF2MDFuYW1lAAAAABlpbmZlAgAAAAAHAABhdjAxbmFtZQAA\
             AAAZaW5mZQIAAAAACAAAYXYwMW5hbWUAAAAAGWluZmUCAAAAAAkAAGF2MDFuYW1lAAAAAFhpcmVmAAAAAAAA\
             ABRkaW1nAAEABAACAAMABAAFAAAADmF1eGwABgABAAIAAAAOYXV4bAAHAAEAAwAAAA5hdXhsAAgAAQAEAAAA\
             DmF1eGwACQABAAUAAAEIaXBycAAAALFpcGNvAAAAFGlzcGUAAAAAAAAAZAAAAFoAAAAMYXYxQ4EADAAAAAAQ\
             cGl4aQAAAAADCAgIAAAAE2NvbHJuY2x4AAEADQAGgAAAABRpc3BlAAAAAAAAAEAAAABAAAAADGF2MUOBABwA\
             AAAADnBpeGkAAAAAAQgAAAA4YXV4QwAAAAB1cm46bXBlZzptcGVnQjpjaWNwOnN5c3RlbXM6YXV4aWxpYXJ5\
             OmFscGhhAAAAAE9pcG1hAAAAAAAAAAkAAQQBggMEAAIEBYIDBAADBAWCAwQABAQFggMEAAUEBYIDBAAGBAWG\
             B4gABwQFhgeIAAgEBYYHiAAJBAWGB4gAAAAQaWRhdAAAAQEAZABaAAAAam1kYXQKBhgVf/+xCDI1HwAUeRUF\
             n/QEwChIb2r/vI5SXTTq/x4QObnS/yA2q/Q8iiZje3B76zc6Y9c+V5o+C8dqAQsKBhgVf/+1QDIZHIAAAWIA\
             hhpBfUdbnnYpNT2HqI7XqVukQA==",
        ),
    ];

    fn file(number: usize) -> Vec<u8> {
        decode_base64(FILES[number].3).expect("a file")
    }

    #[test]
    fn files_come_to_the_pixels_chromium_draws() {
        for (number, (name, size, checksum, _)) in FILES.into_iter().enumerate() {
            let file = file(number);
            assert!(is_avif(&file), "{name}");
            let image = decode_avif(&file).unwrap_or_else(|cause| panic!("{name}: {cause}"));
            let drawn: Vec<u8> = (image.pixels.iter())
                .flat_map(|color| {
                    let alpha = u32::from(color.alpha);
                    let part = |value: u8| ((u32::from(value) * alpha + 127) / 255) as u8;
                    [
                        part(color.red),
                        part(color.green),
                        part(color.blue),
                        color.alpha,
                    ]
                })
                .collect();
            assert_eq!((image.width, image.height), size, "{name}");
            assert_eq!(crc32(&drawn), checksum, "{name}");
        }
    }

    #[test]
    fn files_that_ask_for_something_unknown_are_refused() {
        let (cropped, exact, grid) = (1, 4, 6);
        for (number, from, to) in [
            // a crop under another name, a transfer function without a curve, an item that is
            // not there, another depth than the picture has, a grid of a later version and one
            // that has a cell twice
            (cropped, &b"clap"[..], &b"crop"[..]),
            (exact, b"nclx\0\x01\0\x0d", b"nclx\0\x01\0\x0b"),
            (exact, b"pitm\0\0\0\0\0\x01", b"pitm\0\0\0\0\0\x02"),
            (exact, b"pixi\0\0\0\0\x03\x08", b"pixi\0\0\0\0\x03\x0a"),
            (grid, b"idat\0\0\x01\x01", b"idat\x01\0\x01\x01"),
            (grid, b"\0\x04\0\x05", b"\0\x04\0\x02"),
        ] {
            let mut file = file(number);
            assert!(decode_avif(&file).is_ok());
            let place = (file.windows(from.len())).position(|bytes| bytes == from);
            file[place.expect("its place")..][..to.len()].copy_from_slice(to);
            assert!(decode_avif(&file).is_err(), "{}", to.escape_ascii());
        }
        let other = file(exact)
            .iter()
            .map(u8::to_ascii_uppercase)
            .collect::<Vec<_>>();
        assert!(!is_avif(&other));
    }

    #[test]
    fn broken_files_never_stop_the_decoder() {
        let files: Vec<Vec<u8>> = (0..FILES.len()).map(file).collect();
        let mut state = 0x2545_f491_u32;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as usize % below
        };
        for round in 0..1000 {
            let mut file = files[round % files.len()].clone();
            if round % 4 == 0 {
                file.truncate(random(file.len()));
            } else {
                for _ in 0..=random(4) {
                    let place = random(file.len());
                    file[place] = random(256) as u8;
                }
            }
            let _ = decode_avif(&file);
        }
    }
}
