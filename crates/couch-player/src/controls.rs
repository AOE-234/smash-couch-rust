//! Translate the session packet using the actual 59.0.0 Pro Controller
//! template. The lobby supplies physical bits, not guest Npad button numbers.
//! See CouchGamepad.GetMappedStateSnapshot, NpadController and Hid.UpdateStickButtons.
use couch_session::PlayerInput;
use ryubing_hid::{Pad, Style};

const ASSIGNMENT: [(u8, u8); 14] = [
    (2, 0),
    (1, 1),
    (4, 2),
    (3, 3), // A, B, X and Y follow the Nintendo positions.
    (5, 4),
    (6, 5),
    (7, 6),
    (8, 7), // Stick clicks and shoulder buttons.
    (16, 10),
    (15, 11), // Plus and minus.
    (13, 12),
    (11, 13),
    (14, 14),
    (12, 15),
];

fn stick([x, y]: [f32; 2]) -> [i32; 2] {
    // The pinned profile uses dead zone 0 and range 1. The intermediate
    // signed short is important for negative values and diagonal rounding.
    if !x.is_finite() || !y.is_finite() {
        return [0, 0];
    }
    let magnitude = (x * x + y * y).sqrt().min(1.);
    if magnitude <= 0. {
        return [0, 0];
    }
    let pair = [x, y].map(|axis| {
        let v = (axis / magnitude) * magnitude;
        (v * if v < 0. { 32768. } else { 32767. }) as i16 as f32
    });
    let length = (pair[0] * pair[0] + pair[1] * pair[1]).sqrt();
    pair.map(|n| {
        (if length > 32767. {
            n / length * 32767.
        } else {
            n
        }) as i32
    })
}

pub fn pad(raw: PlayerInput) -> Pad {
    if !raw.live {
        return Pad::default();
    }
    let left = stick(raw.left);
    let right = stick(raw.right);
    let mut buttons = 0;
    for (physical, guest) in ASSIGNMENT {
        if raw.buttons & (1 << physical) != 0 {
            buttons |= 1u64 << guest
        }
    }
    for (axis, bit) in raw.triggers.into_iter().zip([8, 9]) {
        if axis > 0.5 {
            buttons |= 1u64 << bit
        }
    }
    for ([x, y], shift) in [(left, 16), (right, 20)] {
        let boundary = i32::from(i16::MAX) / 2;
        for (index, down) in [x < -boundary, y > boundary, x > boundary, y < -boundary]
            .into_iter()
            .enumerate()
        {
            if down {
                buttons |= 1u64 << (shift + index);
            }
        }
    }
    Pad {
        style: Style::FullKey,
        connected: true,
        buttons,
        left,
        right,
        ..Pad::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crossing_positions_matches_the_pinned_lobby_template() {
        let p = pad(PlayerInput {
            live: true,
            buttons: (1 << 1) | (1 << 4) | (1 << 16) | (1 << 13),
            triggers: [0.5, 0.51],
            ..Default::default()
        });
        assert_eq!(p.buttons, 2 | 4 | (1 << 10) | (1 << 12) | (1 << 9));
        assert_eq!(p.style, Style::FullKey);
    }
    #[test]
    fn diagonal_directions_and_sensor_disconnect() {
        let mut raw = PlayerInput {
            live: true,
            left: [-1., 1.],
            right: [0., -1.],
            ..Default::default()
        };
        let p = pad(raw);
        assert_eq!(p.buttons, (1 << 16) | (1 << 17) | (1 << 23));
        assert_eq!(p.right, [0, -32767]);
        assert!(p.left[0].abs_diff(-23170) <= 2);
        raw.live = false;
        assert_eq!(pad(raw), Pad::default());
    }
}
