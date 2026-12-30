//! Profile pictures as the windows draw them. Rows only carry a number, and
//! zero stands for no picture.
use crate::{
    art,
    link::{ChatId, Picture},
};
use slint::Image;
use std::{collections::HashMap, sync::Arc};

/// Shortest time between two frames. A friend chooses the picture, so its speed
/// must not decide how often a window is drawn.
const LEAST_MS: u32 = 40;

/// How one place shows a picture.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Cut {
    /// Physical pixels.
    pub size: u32,
    pub radius: u32,
    pub gray: bool,
}

struct Face {
    number: i32,
    picture: Arc<Picture>,
    /// First frame in every size that is in use.
    drawn: HashMap<Cut, Image>,
    /// Latest other frame in every size, for places that show it together.
    playing: HashMap<Cut, (usize, Image)>,
}

/// Pictures by friend. The own one has no chat.
#[derive(Default)]
pub struct Faces {
    faces: HashMap<Option<ChatId>, Face>,
    last: i32,
}

impl Faces {
    /// A new picture gets a new number, so that every place draws it again.
    pub fn set(&mut self, chat: Option<ChatId>, picture: Option<Arc<Picture>>) {
        self.faces.remove(&chat);
        if let Some(picture) = picture.filter(|p| !p.frames.is_empty()) {
            self.last += 1;
            let face = Face {
                number: self.last,
                picture,
                drawn: HashMap::new(),
                playing: HashMap::new(),
            };
            self.faces.insert(chat, face);
        }
    }

    pub fn number(&self, chat: Option<ChatId>) -> i32 {
        self.faces.get(&chat).map_or(0, |face| face.number)
    }

    fn picture(&self, number: i32) -> Option<&Picture> {
        let mut faces = self.faces.values();
        let face = faces.find(|face| face.number == number)?;
        Some(&face.picture)
    }

    pub fn frames(&self, number: i32) -> i32 {
        self.picture(number).map_or(0, |p| p.frames.len() as i32)
    }

    /// The frame to show after this one, and the milliseconds until then. A fast
    /// animation skips short frames and keeps its speed.
    pub fn next(&self, number: i32, frame: i32) -> (i32, i64) {
        let frames = self.picture(number).map_or(&[][..], |p| &p.frames);
        let Some(start) = usize::try_from(frame).ok().filter(|f| *f < frames.len()) else {
            return (0, 1000);
        };
        let mut time = frames[start].delay_ms;
        let mut next = (start + 1) % frames.len();
        while time < LEAST_MS && next != start && frames[next].delay_ms < LEAST_MS {
            time += frames[next].delay_ms;
            next = (next + 1) % frames.len();
        }
        (next as i32, i64::from(time.max(LEAST_MS)))
    }

    /// First frame of a friend's picture, for places outside the windows.
    pub fn still(&self, friend: ChatId, cut: Cut) -> Option<image::RgbaImage> {
        let picture = &self.faces.get(&Some(friend))?.picture;
        let rgba = &picture.frames.first()?.rgba;
        art::portrait(rgba, picture.width, picture.height, cut)
    }

    pub fn image(&mut self, number: i32, frame: i32, cut: Cut) -> Image {
        let mut faces = self.faces.values_mut();
        let Some(face) = faces.find(|face| face.number == number) else {
            return Image::default();
        };
        let picture = &face.picture;
        let index = usize::try_from(frame).unwrap_or(0) % picture.frames.len();
        let draw = || {
            let rgba = &picture.frames[index].rgba;
            art::face(rgba, picture.width, picture.height, cut)
        };
        if index > 0 {
            if let Some((at, image)) = face.playing.get(&cut)
                && *at == index
            {
                return image.clone();
            }
            let image = draw();
            face.playing.insert(cut, (index, image.clone()));
            return image;
        }
        face.drawn.entry(cut).or_insert_with(draw).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::PictureFrame;

    fn picture(colors: &[[u8; 4]]) -> Arc<Picture> {
        let frame = |color: &[u8; 4]| PictureFrame {
            delay_ms: 40,
            rgba: color.repeat(64),
        };
        Arc::new(Picture {
            width: 8,
            height: 8,
            frames: colors.iter().map(frame).collect(),
        })
    }

    fn center(image: &Image) -> [u8; 4] {
        let pixels = image.to_rgba8().unwrap();
        let (width, height) = (pixels.width() as usize, pixels.height() as usize);
        let pixel = pixels.as_slice()[height / 2 * width + width / 2];
        [pixel.r, pixel.g, pixel.b, pixel.a]
    }

    const CUT: Cut = Cut {
        size: 32,
        radius: 4,
        gray: false,
    };

    #[test]
    fn the_system_gets_the_first_frame_of_a_friend_with_a_picture() {
        let mut faces = Faces::default();
        let (friend, other) = (ChatId(1), ChatId(2));
        faces.set(None, Some(picture(&[[0, 0, 200, 255]])));
        faces.set(
            Some(friend),
            Some(picture(&[[200, 0, 0, 255], [0, 200, 0, 255]])),
        );
        let still = faces.still(friend, CUT).unwrap();
        assert_eq!(still.dimensions(), (32, 32));
        assert_eq!(still.get_pixel(16, 16).0, [200, 0, 0, 255]);
        assert_eq!(still.get_pixel(0, 0).0[3], 0, "a rounded corner");
        assert!(faces.still(other, CUT).is_none());
    }

    #[test]
    fn a_new_picture_gets_a_new_number_and_none_is_zero() {
        let mut faces = Faces::default();
        let (mine, friend) = (None, Some(ChatId(0)));
        assert_eq!(faces.number(friend), 0);
        faces.set(friend, Some(picture(&[[200, 0, 0, 255]])));
        faces.set(mine, Some(picture(&[[0, 200, 0, 255]])));
        let first = faces.number(friend);
        assert!(first != 0 && first != faces.number(mine));
        assert_eq!(center(&faces.image(first, 0, CUT)), [200, 0, 0, 255]);
        faces.set(friend, Some(picture(&[[0, 0, 200, 255]])));
        let second = faces.number(friend);
        assert!(second != first);
        assert_eq!(center(&faces.image(second, 0, CUT)), [0, 0, 200, 255]);
        assert_eq!(
            faces.image(first, 0, CUT).size().width,
            0,
            "the old one is gone"
        );
        faces.set(friend, None);
        assert_eq!(faces.number(friend), 0);
        assert_eq!(
            center(&faces.image(faces.number(mine), 0, CUT)),
            [0, 200, 0, 255]
        );
        let empty = Arc::new(Picture {
            width: 8,
            height: 8,
            frames: Vec::new(),
        });
        faces.set(friend, Some(empty));
        assert_eq!(faces.number(friend), 0);
    }

    #[test]
    fn frames_follow_each_other_and_offline_is_gray() {
        let mut faces = Faces::default();
        faces.set(None, Some(picture(&[[200, 0, 0, 255], [0, 200, 0, 255]])));
        let number = faces.number(None);
        assert_eq!((faces.frames(number), faces.next(number, 1)), (2, (0, 40)));
        assert_eq!((faces.frames(0), faces.next(0, 0)), (0, (0, 1000)));
        assert_eq!(center(&faces.image(number, 1, CUT)), [0, 200, 0, 255]);
        assert_eq!(center(&faces.image(number, 2, CUT)), [200, 0, 0, 255]);
        assert_eq!(center(&faces.image(number, 1, CUT)), [0, 200, 0, 255]);
        let gray = Cut { gray: true, ..CUT };
        let [r, g, b, a] = center(&faces.image(number, 0, gray));
        assert!(r == g && g == b && a == 255);
        assert_eq!(center(&faces.image(number, 0, CUT)), [200, 0, 0, 255]);
    }

    #[test]
    fn a_fast_animation_skips_frames_and_keeps_its_speed() {
        let mut faces = Faces::default();
        let mut timed = |delays: &[u32]| {
            let mut picture = Arc::unwrap_or_clone(picture(&vec![[9, 9, 9, 255]; delays.len()]));
            for (frame, delay) in picture.frames.iter_mut().zip(delays) {
                frame.delay_ms = *delay;
            }
            faces.set(None, Some(Arc::new(picture)));
            let number = faces.number(None);
            let mut at = 0;
            let mut steps = Vec::new();
            for _ in 0..4 {
                let step = faces.next(number, at);
                at = step.0;
                steps.push(step);
            }
            steps
        };
        assert_eq!(timed(&[20; 5]), [(2, 40), (4, 40), (1, 40), (3, 40)]);
        // A long frame is always seen.
        assert_eq!(
            timed(&[30, 100, 30]),
            [(1, 40), (2, 100), (1, 60), (2, 100)]
        );
        assert_eq!(timed(&[90, 40]), [(1, 90), (0, 40), (1, 90), (0, 40)]);
        // Shorter than one step altogether.
        assert_eq!(timed(&[1, 1]), [(0, 40); 4]);
        assert_eq!(timed(&[0]), [(0, 40); 4]);
    }

    #[test]
    fn only_the_latest_moving_frame_is_kept_in_each_size() {
        let mut faces = Faces::default();
        let colors = [[200, 0, 0, 255], [0, 200, 0, 255], [0, 0, 200, 255]];
        faces.set(None, Some(picture(&colors)));
        let number = faces.number(None);
        let large = Cut { size: 64, ..CUT };
        for (frame, color) in [(1, colors[1]), (2, colors[2]), (1, colors[1])] {
            for cut in [CUT, large, CUT] {
                assert_eq!(center(&faces.image(number, frame, cut)), color);
            }
            assert_eq!(faces.faces[&None].playing.len(), 2);
        }
    }
}
