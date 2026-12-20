//! macOS hardware positions ↔ Linux evdev positions; never send macOS
//! keycodes directly to a Hyprland virtual keyboard.

const KEYS: &[(u16, u32)] = &[
    (0, 30),
    (1, 31),
    (2, 32),
    (3, 33),
    (4, 35),
    (5, 34),
    (6, 44),
    (7, 45),
    (8, 46),
    (9, 47),
    (11, 48),
    (12, 16),
    (13, 17),
    (14, 18),
    (15, 19),
    (16, 21),
    (17, 20),
    (18, 2),
    (19, 3),
    (20, 4),
    (21, 5),
    (22, 7),
    (23, 6),
    (24, 13),
    (25, 10),
    (26, 8),
    (27, 12),
    (28, 9),
    (29, 11),
    (30, 27),
    (31, 24),
    (32, 22),
    (33, 26),
    (34, 23),
    (35, 25),
    (36, 28),
    (37, 38),
    (38, 36),
    (39, 40),
    (40, 37),
    (41, 39),
    (42, 43),
    (43, 51),
    (44, 53),
    (45, 49),
    (46, 50),
    (47, 52),
    (48, 15),
    (49, 57),
    (50, 41),
    (51, 14),
    (53, 1),
    (54, 126),
    (55, 125),
    (56, 42),
    (57, 58),
    (58, 56),
    (59, 29),
    (60, 54),
    (61, 100),
    (62, 97),
    (64, 187), // F17
    (65, 83),
    (67, 55),
    (69, 78),
    (71, 69),
    (75, 98),
    (76, 96),
    (78, 74),
    (81, 117),
    (82, 82),
    (83, 79),
    (84, 80),
    (85, 81),
    (86, 75),
    (87, 76),
    (88, 77),
    (89, 71),
    (91, 72),
    (92, 73),
    (96, 63),
    (97, 64),
    (98, 65),
    (99, 61),
    (100, 66),
    (101, 67),
    (103, 87), // F11
    (105, 99),
    (106, 186), // F16
    (107, 70),
    (109, 68), // F10
    (111, 88), // F12
    (113, 119),
    (114, 110),
    (115, 102),
    (116, 104),
    (117, 111),
    (118, 62),
    (119, 107),
    (120, 60),
    (121, 109),
    (122, 59),
    (123, 105),
    (124, 106),
    (125, 108),
    (126, 103),
    (10, 86),
];

pub fn evdev(mac: u16) -> Option<u32> {
    KEYS.iter().find(|(m, _)| *m == mac).map(|(_, e)| *e)
}

pub fn mac(evdev: u32) -> Option<u16> {
    KEYS.iter().find(|(_, e)| *e == evdev).map(|(m, _)| *m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_keys_use_their_evdev_codes_in_both_directions() {
        // Apple kVK_F10, kVK_F11, kVK_F12, kVK_F16 and kVK_F17 → Linux KEY_F*.
        for (apple, linux) in [(109, 68), (103, 87), (111, 88), (106, 186), (64, 187)] {
            assert_eq!(evdev(apple), Some(linux));
            assert_eq!(mac(linux), Some(apple));
        }
    }

    #[test]
    fn positions_roundtrip_without_collisions() {
        for &(m, e) in KEYS {
            assert_eq!(evdev(m), Some(e));
            assert_eq!(mac(e), Some(m));
        }
        assert_eq!(evdev(0), Some(30)); // A
        assert_eq!(evdev(55), Some(125)); // Command → Super
        assert_eq!(mac(28), Some(36)); // Enter
        assert_eq!(evdev(63), None); // Fn has no evdev equivalent
        assert_eq!(mac(u32::MAX), None);
    }
}
