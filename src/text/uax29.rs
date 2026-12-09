// Compressed four-stage Unicode UAX #29 (Unicode 16.0) grapheme & word break property trie.
// Pack format per u16 entry: bits 0..4 = Grapheme_Cluster_Break, bits 4..9 = Word_Break,
// bit 9 = InCB=Extend, bit 10 = InCB=Linker. Planes 0..=1 indexed via S1 -> S2 -> S3 -> LV -> PALETTE;
// Hangul syllables (U+AC00..=U+D7A3) and Plane 14 tags/variation selectors handled analytically.
const GC_ANY: u8 = 0;
const GC_CR: u8 = 1;
const GC_CONTROL: u8 = 2;
const GC_EXTEND: u8 = 3;
const GC_EXT_PICT: u8 = 4;
const GC_INCB_CONSONANT: u8 = 5;
const GC_L: u8 = 6;
const GC_LF: u8 = 7;
const GC_LV: u8 = 8;
const GC_LVT: u8 = 9;
const GC_PREPEND: u8 = 10;
const GC_RI: u8 = 11;
const GC_SPACING_MARK: u8 = 12;
const GC_T: u8 = 13;
const GC_V: u8 = 14;
const GC_ZWJ: u8 = 15;

const WC_ANY: u8 = 0;
const WC_ALETTER: u8 = 1;
const WC_CR: u8 = 2;
const WC_DOUBLE_QUOTE: u8 = 3;
const WC_EXTEND: u8 = 4;
const WC_EXTEND_NUM_LET: u8 = 5;
const WC_FORMAT: u8 = 6;
const WC_HEBREW_LETTER: u8 = 7;
const WC_KATAKANA: u8 = 8;
const WC_LF: u8 = 9;
const WC_MID_LETTER: u8 = 10;
const WC_MID_NUM: u8 = 11;
const WC_MID_NUM_LET: u8 = 12;
const WC_NEWLINE: u8 = 13;
const WC_NUMERIC: u8 = 14;
const WC_RI: u8 = 15;
const WC_SINGLE_QUOTE: u8 = 16;
const WC_WSEG_SPACE: u8 = 17;
const WC_ZWJ: u8 = 18;

const INCB_EXTEND_BIT: u16 = 1 << 9;
const INCB_LINKER_BIT: u16 = 1 << 10;

const PROP_HANGUL_LV: u16 = (GC_LV as u16) | ((WC_ALETTER as u16) << 4);
const PROP_HANGUL_LVT: u16 = (GC_LVT as u16) | ((WC_ALETTER as u16) << 4);
const PROP_P14_FORMAT: u16 = (GC_CONTROL as u16) | ((WC_FORMAT as u16) << 4);
const PROP_P14_EXTEND: u16 = (GC_EXTEND as u16) | ((WC_EXTEND as u16) << 4) | INCB_EXTEND_BIT;
const PROP_P14_CONTROL: u16 = GC_CONTROL as u16;

const PALETTE: [u16; 30] = [
    0x000, 0x010, 0x004, 0x243, 0x0E0, 0x015, 0x04C, 0x080, 0x005, 0x01D, 0x016, 0x01E,
    0x070, 0x062, 0x002, 0x040, 0x0FB, 0x443, 0x01A, 0x110, 0x0EA, 0x0B0, 0x050, 0x0A0,
    0x0C0, 0x014, 0x0D2, 0x00C, 0x043, 0x32F,
];

const S1: [u8; 512] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    16, 17, 18, 19, 20, 1, 21, 22, 23, 24, 25, 26, 27, 28, 1, 29,
    30, 31, 32, 33, 34, 35, 36, 37, 32, 38, 32, 39, 40, 41, 42, 32,
    43, 44, 45, 46, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    1, 1, 1, 1, 47, 1, 48, 49, 50, 51, 52, 53, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 54, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 55, 1, 56, 57, 58,
    59, 60, 61, 62, 63, 64, 1, 65, 66, 67, 68, 69, 70, 71, 72, 73,
    74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89,
    1, 1, 1, 90, 91, 92, 32, 32, 32, 32, 32, 32, 32, 32, 32, 93,
    1, 1, 1, 1, 94, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 95, 1, 1, 96, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 97, 32, 32, 32, 32, 32, 32, 1, 1, 98, 99, 32, 100, 101, 102,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 103,
    104, 105, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 106, 32, 32, 32,
    32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 107, 32, 32, 108,
    32, 109, 110, 32, 111, 112, 113, 114, 32, 32, 115, 32, 32, 32, 32, 116,
    117, 118, 119, 32, 120, 121, 122, 123, 124, 125, 32, 32, 32, 32, 126, 32,
    127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 107, 138, 138, 138, 139,
];

const S2: [u16; 1120] = [
    0, 0, 0, 0, 10, 6, 14, 14, 20, 20, 20, 20, 20, 20, 20, 20,
    20, 20, 20, 20, 20, 20, 21, 20, 25, 25, 25, 30, 34, 43, 20, 36,
    20, 20, 20, 20, 56, 20, 20, 20, 20, 49, 58, 20, 62, 26, 70, 73,
    90, 20, 79, 94, 20, 20, 97, 101, 76, 105, 118, 20, 20, 124, 133, 139,
    120, 143, 39, 149, 158, 20, 169, 180, 200, 203, 207, 214, 221, 210, 228, 232,
    236, 239, 243, 247, 259, 217, 266, 272, 276, 224, 283, 287, 296, 300, 304, 313,
    325, 262, 332, 336, 345, 255, 364, 368, 380, 279, 387, 406, 413, 135, 421, 425,
    0, 66, 439, 0, 0, 86, 127, 0, 268, 129, 50, 196, 451, 81, 455, 0,
    478, 484, 176, 488, 501, 20, 505, 44, 511, 511, 511, 516, 516, 519, 520, 520,
    20, 20, 152, 20, 431, 151, 155, 20, 430, 20, 52, 0, 433, 20, 20, 445,
    51, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 525, 536, 20, 20, 544,
    507, 527, 550, 557, 478, 480, 589, 355, 174, 20, 20, 392, 593, 579, 20, 581,
    594, 606, 313, 0, 0, 0, 145, 0, 602, 478, 491, 610, 441, 163, 107, 161,
    614, 328, 640, 185, 646, 651, 20, 655, 20, 662, 636, 622, 149, 672, 188, 676,
    20, 20, 20, 20, 20, 20, 25, 25, 445, 20, 447, 622, 20, 680, 688, 686,
    695, 699, 703, 707, 194, 0, 163, 111, 711, 715, 565, 20, 546, 250, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 1, 290, 0, 0, 0, 0, 307, 341,
    0, 0, 0, 0, 0, 252, 719, 725, 0, 0, 0, 0, 0, 3, 291, 114,
    735, 739, 743, 758, 309, 762, 766, 360, 782, 399, 786, 320, 315, 801, 0, 0,
    0, 338, 0, 0, 0, 0, 0, 0, 317, 0, 357, 0, 0, 0, 0, 0,
    20, 20, 20, 20, 20, 20, 20, 807, 20, 505, 20, 811, 595, 815, 815, 25,
    0, 371, 0, 0, 0, 0, 0, 0, 823, 402, 0, 0, 292, 375, 375, 376,
    621, 49, 20, 20, 596, 20, 0, 373, 0, 0, 0, 0, 396, 0, 373, 827,
    375, 375, 831, 0, 0, 0, 0, 0, 20, 20, 20, 20, 835, 0, 428, 622,
    840, 849, 20, 853, 720, 20, 20, 819, 391, 20, 20, 20, 20, 20, 842, 530,
    857, 865, 20, 859, 870, 875, 888, 165, 133, 892, 898, 512, 902, 383, 908, 912,
    20, 884, 916, 920, 0, 540, 924, 617, 928, 817, 20, 932, 20, 20, 647, 958,
    0, 0, 0, 0, 0, 553, 962, 521, 966, 970, 974, 20, 20, 894, 560, 20,
    20, 622, 428, 20, 934, 20, 434, 567, 171, 182, 573, 576, 20, 20, 20, 871,
    980, 532, 984, 988, 989, 594, 409, 585, 949, 16, 624, 0, 20, 20, 20, 937,
    0, 0, 20, 843, 0, 0, 0, 321, 0, 0, 0, 0, 842, 20, 393, 113,
    20, 620, 149, 721, 622, 20, 570, 0, 20, 20, 20, 20, 622, 443, 946, 951,
    20, 993, 20, 691, 46, 999, 20, 859, 20, 595, 581, 434, 38, 976, 0, 0,
    944, 995, 581, 595, 594, 0, 0, 1003, 581, 1007, 1007, 0, 20, 21, 0, 0,
    1013, 904, 0, 842, 842, 0, 50, 1017, 20, 581, 581, 537, 894, 0, 0, 0,
    20, 20, 394, 0, 20, 537, 20, 537, 20, 1021, 133, 1025, 583, 0, 0, 0,
    0, 0, 0, 0, 20, 1034, 416, 417, 842, 390, 1038, 428, 1044, 428, 836, 595,
    1048, 1027, 494, 1055, 1059, 1064, 1068, 1074, 1078, 1085, 1092, 1070, 1059, 1094, 1098, 0,
    1102, 1107, 1111, 0, 1115, 1127, 1049, 1133, 1137, 1140, 1144, 1151, 1155, 1081, 1161, 1165,
    20, 1120, 1169, 726, 20, 1129, 1173, 0, 0, 0, 0, 0, 20, 1051, 1040, 0,
    20, 1177, 1181, 0, 20, 1185, 633, 1189, 435, 1193, 0, 0, 0, 0, 0, 0,
    20, 1197, 0, 0, 0, 20, 20, 642, 1201, 1157, 1208, 0, 0, 935, 1212, 1216,
    1220, 1204, 1226, 1079, 1230, 428, 20, 392, 0, 0, 0, 1234, 0, 0, 20, 631,
    1238, 1244, 631, 599, 1240, 191, 0, 0, 1248, 1250, 1254, 1118, 1258, 443, 951, 355,
    0, 0, 0, 0, 0, 0, 0, 1262, 1266, 1222, 1270, 0, 0, 629, 0, 0,
    20, 20, 20, 20, 1007, 0, 0, 0, 20, 20, 20, 596, 20, 20, 20, 20,
    20, 20, 861, 0, 0, 0, 0, 0, 0, 0, 0, 0, 428, 20, 20, 393,
    20, 1274, 1278, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 937,
    20, 20, 597, 0, 0, 0, 0, 0, 720, 1030, 0, 0, 0, 0, 0, 0,
    20, 392, 594, 443, 20, 594, 443, 626, 20, 1282, 954, 562, 433, 0, 0, 0,
    0, 0, 20, 1286, 0, 0, 0, 0, 0, 0, 20, 20, 0, 1060, 859, 0,
    20, 20, 1290, 878, 881, 0, 0, 1294, 0, 0, 0, 0, 0, 0, 0, 658,
    1298, 0, 0, 0, 0, 0, 0, 0, 0, 1302, 665, 1306, 0, 0, 0, 0,
    20, 20, 20, 939, 1310, 1314, 0, 0, 0, 0, 0, 0, 0, 0, 0, 668,
    25, 109, 494, 0, 0, 0, 0, 0, 0, 0, 0, 1318, 1322, 749, 0, 0,
    0, 0, 1326, 0, 0, 0, 0, 0, 20, 20, 1330, 20, 1333, 1337, 950, 20,
    1341, 1345, 683, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 1349, 347, 44,
    1330, 1330, 15, 15, 1238, 1238, 350, 352, 25, 1123, 25, 83, 866, 64, 0, 0,
    594, 1147, 0, 0, 0, 0, 0, 0, 1356, 1360, 20, 582, 769, 0, 0, 0,
    20, 941, 1088, 0, 0, 0, 0, 0, 0, 0, 0, 0, 428, 1352, 20, 1363,
    0, 0, 0, 0, 0, 0, 428, 1363, 0, 0, 0, 0, 0, 0, 428, 1367,
    0, 0, 0, 0, 0, 0, 594, 1371, 0, 0, 0, 0, 0, 0, 0, 1375,
    20, 20, 20, 20, 20, 20, 845, 0, 20, 20, 1379, 0, 0, 0, 0, 0,
    950, 1383, 1387, 1391, 1103, 1395, 0, 0, 1399, 772, 0, 0, 728, 775, 803, 751,
    0, 428, 932, 1009, 1403, 752, 463, 1407, 1411, 778, 461, 753, 463, 463, 463, 463,
    463, 1415, 463, 463, 474, 463, 463, 731, 463, 463, 463, 463, 463, 463, 463, 464,
    463, 468, 789, 1418, 746, 1422, 1426, 1430, 463, 463, 791, 0, 463, 463, 471, 1434,
    0, 0, 0, 0, 0, 0, 456, 463, 772, 0, 497, 0, 794, 797, 459, 463,
    729, 754, 467, 463, 463, 463, 463, 463, 0, 0, 495, 752, 463, 463, 463, 463,
    463, 463, 463, 463, 463, 463, 463, 463, 463, 463, 463, 463, 463, 463, 463, 468,
];

const S3: [u16; 1438] = [
    0, 0, 0, 0, 548, 206, 0, 198, 190, 162, 173, 179, 179, 179, 33, 33,
    34, 33, 33, 751, 33, 33, 33, 33, 99, 10, 10, 10, 10, 12, 10, 10,
    36, 226, 165, 259, 33, 33, 35, 33, 33, 33, 1113, 39, 33, 33, 33, 38,
    751, 33, 33, 32, 33, 33, 33, 846, 272, 351, 33, 33, 34, 264, 33, 231,
    274, 10, 0, 0, 1105, 137, 87, 0, 621, 621, 635, 642, 0, 1, 444, 33,
    53, 10, 10, 10, 135, 489, 0, 0, 1105, 135, 669, 220, 10, 402, 240, 480,
    352, 33, 33, 301, 503, 69, 17, 240, 780, 33, 33, 10, 10, 10, 134, 10,
    10, 139, 0, 0, 0, 555, 10, 716, 33, 33, 50, 970, 50, 10, 77, 0,
    11, 240, 246, 81, 1120, 240, 954, 33, 33, 39, 283, 33, 53, 19, 1351, 1109,
    306, 0, 0, 240, 245, 33, 110, 33, 33, 107, 34, 107, 33, 34, 33, 32,
    673, 10, 136, 0, 0, 10, 10, 351, 469, 33, 54, 10, 10, 1043, 0, 496,
    240, 246, 1063, 1466, 1359, 10, 10, 10, 791, 0, 341, 136, 0, 0, 15, 10,
    1185, 1210, 0, 0, 33, 514, 274, 56, 731, 33, 735, 125, 125, 125, 902, 66,
    1086, 55, 125, 1280, 1382, 1153, 474, 240, 32, 125, 1280, 1287, 1196, 745, 43, 288,
    125, 1280, 1287, 1388, 1179, 156, 79, 370, 474, 240, 1077, 407, 509, 516, 47, 33,
    40, 461, 698, 920, 311, 412, 282, 234, 240, 1401, 0, 549, 0, 0, 99, 33,
    40, 37, 1173, 509, 35, 689, 125, 1280, 125, 1388, 1227, 1159, 78, 0, 0, 138,
    474, 240, 0, 726, 28, 43, 288, 125, 125, 125, 740, 1179, 364, 339, 370, 474,
    240, 379, 0, 204, 0, 0, 0, 538, 117, 758, 107, 457, 520, 758, 33, 23,
    1413, 870, 112, 0, 205, 0, 0, 597, 583, 234, 240, 0, 0, 553, 0, 0,
    547, 0, 0, 0, 489, 1427, 36, 120, 125, 125, 129, 57, 1460, 92, 425, 694,
    474, 240, 0, 0, 546, 0, 570, 558, 559, 745, 36, 40, 33, 33, 38, 1441,
    240, 240, 240, 240, 246, 0, 0, 587, 0, 549, 573, 1343, 533, 713, 425, 101,
    474, 240, 485, 0, 98, 0, 0, 387, 387, 387, 387, 392, 1437, 36, 120, 125,
    125, 1292, 913, 1474, 1481, 438, 98, 0, 33, 33, 33, 78, 0, 0, 205, 611,
    204, 547, 0, 342, 1750, 796, 474, 240, 0, 48, 48, 48, 785, 28, 33, 34,
    48, 0, 0, 0, 342, 34, 492, 704, 858, 234, 240, 826, 0, 0, 33, 33,
    107, 33, 33, 0, 0, 0, 675, 79, 11, 240, 246, 240, 246, 33, 33, 42,
    42, 33, 839, 13, 51, 10, 274, 80, 0, 0, 0, 597, 571, 0, 570, 571,
    571, 571, 571, 573, 571, 571, 571, 599, 937, 808, 571, 571, 1337, 807, 1061, 1061,
    1061, 1061, 1468, 57, 1061, 1489, 329, 1503, 1509, 1516, 1537, 1061, 1061, 1542, 11, 0,
    0, 0, 571, 0, 597, 1522, 1529, 240, 1266, 35, 432, 33, 33, 1251, 98, 1556,
    1556, 1556, 1556, 1559, 1567, 1567, 1567, 1567, 1009, 1009, 1009, 1009, 1013, 33, 43, 33,
    33, 1576, 0, 0, 32, 33, 33, 787, 147, 33, 33, 110, 0, 0, 1232, 338,
    33, 758, 33, 78, 554, 550, 33, 33, 1098, 0, 0, 1567, 1567, 33, 36, 995,
    0, 0, 1018, 33, 33, 100, 466, 0, 0, 33, 109, 33, 513, 0, 661, 820,
    0, 0, 36, 33, 1326, 33, 33, 42, 0, 0, 0, 179, 186, 859, 66, 1495,
    489, 965, 33, 33, 33, 34, 0, 0, 0, 48, 33, 33, 148, 1592, 60, 1548,
    863, 1584, 321, 58, 64, 307, 730, 296, 122, 125, 1785, 719, 0, 100, 33, 33,
    33, 42, 33, 42, 135, 0, 0, 78, 0, 240, 246, 240, 240, 1655, 240, 954,
    1069, 1074, 240, 246, 0, 98, 1600, 125, 125, 125, 1450, 1612, 1190, 240, 1447, 149,
    1616, 136, 0, 0, 391, 1931, 356, 63, 911, 0, 0, 928, 0, 0, 240, 246,
    33, 33, 33, 45, 329, 1315, 764, 76, 33, 33, 36, 989, 48, 40, 33, 514,
    103, 514, 44, 109, 0, 33, 38, 1673, 1687, 0, 1695, 251, 1703, 0, 208, 215,
    611, 647, 140, 1028, 1034, 163, 98, 435, 48, 283, 513, 836, 263, 33, 1711, 1730,
    33, 33, 33, 50, 137, 33, 111, 0, 0, 0, 554, 571, 571, 801, 1955, 600,
    206, 591, 587, 578, 934, 0, 559, 610, 571, 558, 205, 556, 604, 0, 849, 0,
    0, 544, 571, 571, 571, 567, 581, 204, 0, 589, 560, 548, 550, 545, 546, 561,
    583, 0, 79, 0, 0, 554, 0, 0, 205, 204, 0, 205, 597, 567, 1049, 573,
    654, 207, 588, 652, 564, 0, 598, 571, 571, 0, 0, 571, 0, 0, 544, 0,
    554, 611, 0, 204, 205, 204, 0, 514, 761, 21, 0, 33, 98, 0, 79, 34,
    34, 34, 34, 33, 33, 138, 0, 1679, 0, 0, 0, 387, 387, 387, 388, 387,
    387, 387, 0, 33, 514, 0, 0, 0, 33, 514, 33, 33, 33, 514, 0, 11,
    0, 240, 1761, 0, 0, 33, 148, 15, 276, 1321, 442, 33, 33, 109, 0, 0,
    0, 1432, 490, 0, 0, 341, 1092, 33, 33, 33, 1021, 33, 33, 356, 1126, 1126,
    1126, 1126, 79, 1300, 33, 972, 916, 0, 1130, 0, 240, 246, 50, 134, 33, 33,
    111, 0, 148, 10, 335, 0, 731, 292, 125, 125, 1149, 314, 97, 98, 240, 246,
    1769, 1061, 240, 1777, 442, 151, 240, 246, 1061, 1061, 1140, 1055, 412, 0, 0, 0,
    41, 41, 41, 0, 33, 111, 33, 33, 48, 33, 33, 33, 110, 33, 514, 67,
    42, 40, 33, 33, 109, 33, 37, 33, 33, 33, 109, 0, 240, 246, 1455, 1665,
    240, 246, 1568, 1006, 1009, 1009, 34, 0, 1018, 614, 621, 630, 622, 624, 1816, 621,
    33, 33, 40, 110, 248, 816, 240, 1824, 32, 33, 33, 110, 381, 387, 387, 387,
    396, 33, 0, 33, 33, 35, 879, 39, 33, 39, 463, 33, 33, 1643, 0, 33,
    33, 33, 111, 962, 956, 1808, 340, 1277, 1147, 1095, 0, 0, 0, 52, 0, 240,
    246, 42, 1166, 33, 33, 33, 10, 1789, 240, 246, 33, 1832, 111, 0, 50, 10,
    139, 0, 0, 1096, 1251, 0, 0, 0, 986, 33, 33, 33, 148, 1419, 1205, 234,
    240, 73, 79, 732, 33, 33, 33, 47, 33, 33, 908, 1133, 925, 830, 33, 33,
    449, 0, 33, 78, 240, 246, 1241, 125, 125, 125, 125, 1244, 1295, 126, 326, 1260,
    240, 1939, 0, 0, 895, 0, 33, 33, 1305, 56, 1840, 1221, 240, 1848, 33, 33,
    39, 33, 109, 33, 1304, 1632, 113, 1405, 0, 0, 0, 34, 263, 33, 35, 40,
    33, 33, 355, 10, 10, 11, 341, 33, 78, 33, 33, 1295, 680, 64, 137, 240,
    246, 1638, 43, 47, 33, 40, 753, 1856, 1862, 1722, 112, 100, 110, 0, 0, 769,
    135, 135, 0, 125, 374, 125, 125, 865, 772, 708, 1795, 421, 0, 429, 0, 0,
    0, 1309, 110, 240, 1877, 685, 0, 240, 246, 33, 33, 64, 976, 875, 0, 240,
    246, 33, 1660, 10, 78, 244, 0, 0, 0, 324, 136, 240, 246, 33, 1304, 10,
    1214, 1148, 1273, 1284, 125, 125, 130, 1891, 1869, 0, 240, 246, 33, 33, 907, 1083,
    1883, 0, 0, 0, 132, 1241, 125, 125, 1626, 852, 414, 0, 727, 1622, 1604, 8,
    56, 1899, 981, 0, 0, 0, 33, 40, 33, 33, 342, 10, 33, 353, 11, 331,
    34, 39, 33, 33, 1393, 84, 344, 0, 240, 246, 33, 358, 528, 78, 33, 33,
    1716, 0, 1801, 125, 1280, 125, 95, 0, 240, 1907, 33, 33, 1034, 1034, 445, 10,
    134, 0, 33, 33, 11, 0, 1735, 1742, 240, 246, 33, 1915, 1201, 1126, 1923, 0,
    138, 0, 542, 0, 0, 0, 1753, 0, 0, 0, 383, 0, 0, 0, 33, 78,
    33, 523, 1038, 0, 0, 0, 339, 1255, 1364, 1369, 309, 136, 0, 0, 312, 0,
    0, 0, 33, 33, 36, 33, 33, 33, 36, 453, 749, 33, 260, 35, 45, 36,
    36, 33, 33, 33, 106, 42, 33, 33, 33, 446, 0, 0, 11, 10, 10, 1236,
    88, 137, 33, 33, 52, 240, 246, 33, 50, 1947, 245, 1317, 50, 447, 99, 34,
    750, 33, 34, 52, 1374, 240, 246, 885, 32, 38, 891, 435, 841, 885, 839, 885,
    38, 38, 282, 104, 39, 33, 109, 999, 0, 0, 0, 33, 1647, 570, 559, 940,
    946, 946, 946, 570, 571, 0, 1001, 595, 571, 571, 571, 205, 596, 559, 546, 204,
    549, 999, 811, 0, 812, 563, 657, 551, 1000, 597, 599, 1333, 596, 571,
];

const LV: [u8; 1963] = [
    0, 0, 0, 0, 0, 0, 0, 0, 18, 18, 3, 3, 3, 3, 3, 3, 3, 3, 0, 3,
    3, 3, 3, 1, 1, 0, 0, 0, 0, 3, 6, 6, 0, 1, 1, 1, 1, 1, 1, 1,
    1, 0, 1, 1, 1, 1, 1, 1, 0, 0, 1, 1, 1, 1, 1, 1, 3, 3, 3, 3,
    3, 3, 3, 6, 6, 6, 6, 3, 3, 3, 3, 3, 3, 3, 1, 1, 3, 3, 1, 0,
    0, 0, 0, 0, 0, 0, 3, 0, 3, 3, 0, 3, 3, 0, 3, 3, 3, 17, 0, 0,
    0, 0, 0, 0, 0, 1, 1, 1, 0, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 3,
    1, 0, 1, 1, 1, 5, 5, 5, 5, 5, 5, 5, 5, 3, 3, 3, 3, 3, 3, 3,
    0, 0, 0, 0, 0, 0, 0, 19, 1, 1, 1, 1, 1, 1, 1, 3, 6, 0, 0, 6,
    6, 17, 1, 0, 1, 0, 0, 0, 0, 0, 0, 1, 23, 14, 14, 14, 14, 14, 26, 14,
    14, 14, 14, 14, 14, 14, 14, 13, 13, 13, 0, 0, 0, 0, 0, 1, 0, 23, 0, 2,
    1, 0, 0, 13, 2, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 22, 0, 0, 0, 21,
    0, 0, 0, 0, 21, 21, 0, 0, 1, 1, 1, 1, 21, 1, 0, 0, 0, 0, 0, 0,
    4, 4, 4, 4, 4, 4, 4, 4, 0, 0, 0, 0, 0, 0, 0, 24, 0, 0, 23, 1,
    1, 1, 0, 1, 0, 1, 1, 1, 1, 0, 1, 23, 1, 1, 0, 3, 3, 3, 3, 3,
    3, 3, 0, 1, 1, 1, 1, 0, 1, 0, 0, 1, 1, 5, 5, 5, 1, 1, 1, 5,
    5, 1, 1, 1, 1, 0, 1, 3, 3, 3, 3, 3, 0, 0, 3, 3, 3, 0, 0, 0,
    0, 17, 15, 3, 15, 15, 3, 3, 3, 3, 6, 3, 3, 3, 3, 3, 3, 6, 3, 0,
    0, 0, 0, 0, 3, 3, 3, 3, 3, 3, 18, 3, 3, 1, 1, 1, 1, 1, 1, 1,
    6, 6, 6, 6, 6, 0, 0, 6, 6, 17, 0, 0, 0, 0, 5, 5, 0, 5, 0, 0,
    5, 0, 0, 0, 0, 0, 0, 7, 7, 7, 7, 7, 7, 7, 7, 0, 7, 7, 7, 7,
    7, 7, 3, 3, 3, 0, 13, 0, 0, 0, 0, 1, 0, 3, 0, 0, 0, 0, 0, 0,
    0, 17, 18, 3, 1, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 1, 0, 0,
    0, 0, 1, 1, 1, 3, 1, 1, 1, 1, 1, 1, 3, 0, 0, 1, 0, 0, 1, 1,
    0, 1, 0, 1, 1, 0, 1, 1, 0, 0, 0, 0, 1, 0, 1, 1, 3, 3, 0, 0,
    4, 4, 0, 4, 21, 0, 1, 1, 6, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 3,
    3, 3, 13, 3, 3, 3, 3, 3, 20, 0, 3, 3, 6, 0, 1, 1, 1, 1, 1, 0,
    0, 0, 0, 1, 1, 0, 0, 0, 3, 3, 0, 6, 6, 3, 6, 3, 6, 6, 0, 3,
    3, 7, 7, 0, 0, 0, 0, 0, 0, 0, 2, 2, 0, 0, 0, 0, 0, 0, 2, 2,
    2, 2, 0, 0, 0, 0, 0, 2, 2, 2, 0, 2, 2, 2, 2, 2, 2, 2, 2, 0,
    2, 2, 0, 0, 2, 0, 2, 2, 0, 0, 0, 0, 2, 0, 0, 2, 2, 0, 0, 2,
    2, 2, 2, 2, 2, 0, 0, 0, 0, 2, 2, 0, 2, 0, 0, 0, 0, 0, 0, 12,
    3, 12, 12, 12, 12, 12, 12, 12, 12, 0, 12, 0, 12, 12, 12, 12, 12, 12, 0, 0,
    0, 0, 12, 12, 12, 1, 23, 0, 0, 0, 0, 22, 0, 0, 0, 0, 2, 0, 2, 0,
    2, 0, 0, 0, 0, 0, 22, 22, 22, 20, 20, 20, 20, 20, 20, 0, 0, 0, 0, 0,
    3, 6, 3, 6, 6, 3, 6, 3, 3, 1, 1, 0, 1, 1, 5, 5, 5, 0, 1, 1,
    0, 0, 3, 0, 6, 6, 3, 3, 3, 0, 3, 0, 0, 3, 0, 3, 3, 3, 3, 0,
    0, 1, 1, 1, 6, 17, 0, 5, 3, 3, 3, 3, 3, 3, 6, 1, 1, 1, 1, 1,
    5, 5, 5, 3, 3, 1, 3, 6, 6, 0, 1, 1, 1, 1, 0, 1, 1, 0, 1, 1,
    1, 0, 0, 0, 1, 1, 1, 1, 3, 1, 1, 6, 6, 0, 0, 3, 3, 3, 17, 18,
    4, 4, 1, 1, 1, 0, 0, 1, 1, 1, 0, 0, 0, 0, 22, 22, 0, 0, 0, 1,
    1, 2, 0, 0, 2, 2, 2, 0, 2, 2, 2, 0, 0, 2, 2, 2, 0, 0, 0, 0,
    21, 0, 24, 0, 21, 23, 0, 0, 6, 6, 0, 0, 0, 0, 0, 20, 0, 0, 2, 0,
    1, 0, 1, 0, 1, 0, 1, 1, 1, 0, 0, 3, 3, 3, 3, 0, 0, 0, 6, 6,
    6, 6, 6, 6, 6, 3, 6, 6, 6, 6, 6, 0, 6, 6, 6, 3, 0, 0, 0, 1,
    0, 0, 0, 1, 0, 0, 1, 1, 0, 1, 0, 0, 1, 0, 1, 0, 0, 0, 0, 5,
    6, 6, 5, 5, 3, 6, 3, 1, 6, 6, 6, 3, 3, 3, 3, 6, 6, 3, 3, 6,
    6, 3, 3, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 7, 0, 0, 2, 0, 0, 0,
    2, 2, 2, 2, 2, 2, 16, 16, 16, 16, 16, 16, 16, 16, 4, 4, 1, 1, 1, 1,
    1, 1, 25, 25, 1, 1, 1, 1, 1, 1, 3, 3, 1, 3, 3, 3, 3, 3, 3, 6,
    6, 3, 6, 3, 3, 3, 6, 3, 6, 1, 1, 1, 1, 1, 0, 1, 0, 3, 3, 0,
    0, 0, 0, 2, 0, 0, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9, 0, 0, 0,
    0, 1, 1, 1, 1, 1, 0, 0, 13, 13, 13, 13, 13, 14, 13, 13, 13, 13, 13, 13,
    13, 13, 0, 0, 0, 0, 23, 0, 0, 0, 0, 2, 0, 0, 2, 0, 0, 8, 15, 3,
    15, 8, 8, 8, 8, 8, 8, 8, 8, 6, 6, 3, 3, 17, 5, 5, 5, 5, 5, 0,
    0, 0, 0, 0, 0, 3, 3, 6, 6, 6, 6, 17, 6, 6, 1, 1, 1, 1, 1, 1,
    3, 3, 0, 0, 0, 0, 3, 0, 27, 3, 3, 3, 3, 1, 3, 3, 3, 0, 0, 0,
    0, 3, 0, 0, 0, 0, 6, 6, 6, 6, 6, 6, 6, 6, 3, 3, 0, 0, 20, 0,
    0, 8, 8, 8, 0, 0, 0, 0, 5, 5, 5, 5, 5, 5, 5, 0, 0, 3, 1, 3,
    6, 0, 6, 6, 17, 0, 0, 3, 3, 3, 3, 3, 0, 1, 1, 0, 0, 3, 1, 6,
    3, 3, 3, 3, 0, 0, 6, 3, 3, 3, 3, 3, 3, 17, 3, 3, 5, 5, 0, 0,
    3, 1, 6, 6, 6, 6, 6, 6, 6, 3, 3, 6, 3, 3, 6, 3, 3, 0, 0, 0,
    0, 0, 3, 3, 3, 3, 0, 6, 3, 3, 3, 3, 3, 0, 3, 3, 3, 0, 0, 3,
    3, 3, 3, 3, 5, 5, 5, 5, 5, 5, 0, 1, 1, 3, 3, 3, 3, 0, 0, 0,
    3, 3, 3, 17, 3, 0, 4, 4, 15, 15, 15, 3, 0, 0, 5, 0, 0, 5, 5, 5,
    5, 0, 5, 5, 5, 5, 5, 5, 0, 5, 5, 0, 5, 5, 5, 3, 6, 6, 3, 3,
    3, 3, 3, 1, 1, 1, 1, 1, 6, 6, 6, 3, 3, 3, 6, 3, 1, 1, 1, 1,
    3, 1, 1, 3, 1, 1, 1, 3, 1, 0, 0, 0, 0, 0, 2, 0, 2, 2, 2, 2,
    2, 0, 0, 2, 2, 2, 0, 0, 2, 0, 0, 21, 0, 1, 0, 0, 3, 0, 0, 3,
    3, 20, 3, 3, 3, 3, 3, 13, 13, 13, 13, 13, 3, 3, 3, 3, 3, 1, 0, 0,
    0, 0, 5, 0, 5, 0, 0, 0, 5, 5, 0, 0, 3, 1, 3, 3, 3, 3, 3, 3,
    0, 3, 3, 1, 1, 1, 3, 0, 0, 0, 0, 0, 0, 3, 6, 6, 0, 0, 0, 6,
    6, 3, 3, 3, 3, 0, 0, 3, 6, 6, 6, 3, 1, 1, 1, 6, 6, 3, 3, 6,
    6, 1, 1, 1, 1, 0, 0, 4, 4, 1, 5, 5, 5, 1, 1, 1, 1, 1, 6, 6,
    3, 6, 6, 6, 6, 0, 3, 3, 8, 8, 8, 8, 3, 3, 6, 3, 3, 3, 3, 0,
    6, 6, 0, 6, 6, 6, 17, 18, 0, 8, 8, 8, 15, 15, 3, 3, 3, 17, 3, 0,
    0, 0, 0, 15, 17, 3, 6, 6, 3, 3, 8, 15, 15, 15, 8, 8, 15, 15, 15, 15,
    15, 15, 8, 8, 3, 15, 6, 3, 3, 15, 15, 15, 15, 15, 3, 8, 15, 8, 3, 3,
    3, 3, 8, 8, 8, 8, 8, 6, 3, 6, 6, 6, 0, 0, 0, 0, 10, 10, 10, 10,
    10, 10, 10, 10, 0, 0, 0, 11, 11, 11, 11, 11, 11, 11, 11, 0, 1, 1, 3, 3,
    3, 0, 0, 0, 6, 3, 3, 3, 0, 0, 0, 0, 3, 6, 6, 3, 0, 0, 0, 0,
    3, 3, 6, 5, 5, 5, 5, 5, 18, 18, 18, 18, 5, 6, 3, 3, 3, 3, 6, 6,
    6, 3, 6, 3, 3, 3, 5, 5, 5, 5, 6, 6, 3, 3, 6, 6, 3, 3, 3, 3,
    6, 6, 0, 1, 1, 1, 0, 1, 1, 0, 0, 0, 0, 2, 0, 4, 4, 0, 0, 0,
    1, 1, 1, 3, 6, 3, 6, 6, 0, 6, 3, 0, 0, 19, 19, 19, 19, 19, 19, 19,
    0, 0, 0, 0, 1, 0, 0, 19, 19, 19, 14, 28, 29, 13, 13, 24, 24, 0, 0, 0,
    0, 0, 0, 26, 26, 13, 13, 13, 13, 13, 22, 1, 25, 0, 0, 1, 1, 1, 1, 3,
    3, 6, 6, 0, 0, 6, 6, 3, 0, 0, 1, 1, 25, 1, 1, 1, 1, 1, 11, 1,
    1, 1, 11, 11, 11, 1, 1, 0, 0, 0, 2, 7, 7, 7, 7, 7, 0, 0, 0, 0,
    0, 4, 4, 1, 1, 0, 0, 0, 0, 8, 8, 8, 8, 8, 3, 0, 8, 4, 4, 8,
    8, 8, 8, 8, 0, 5, 5, 5, 6, 3, 3, 6, 6, 6, 3, 3, 3, 6, 0, 6,
    6, 3, 3, 18, 6, 5, 5, 5, 5, 3, 3, 3, 0, 3, 3, 0, 12, 12, 0, 12,
    12, 0, 12, 12, 4, 4, 23, 21, 0, 0, 0, 0, 1, 1, 0, 3, 3, 0, 0, 0,
    3, 1, 18, 18, 1, 0, 0, 0, 4, 4, 1, 0, 1, 0, 0, 0, 1, 1, 0, 3,
    3, 1, 3, 6, 6, 6, 6, 0, 0, 6, 18, 6, 3, 0, 0, 0, 0, 4, 4, 0,
    0, 0, 0, 3, 1, 0, 1, 6, 0, 0, 0, 3, 6, 1, 3, 3, 3, 3, 0, 3,
    17, 0, 0, 0, 1, 0, 0, 4, 4, 3, 0, 0, 0, 0, 0, 1, 1, 1, 0, 0,
    0, 0, 3, 1, 1, 0, 1, 3, 0, 0, 0, 7, 7, 7, 7, 0, 7, 7, 0, 4,
    4, 0, 0, 0, 0, 1, 0, 1, 4, 4, 4, 4, 4, 4, 4, 2, 2, 2, 3, 3,
    3, 3, 3,
];

#[inline]
fn gcat(p: u16) -> u8 {
    (p & 0x0F) as u8
}

#[inline]
fn wcat(p: u16) -> u8 {
    ((p >> 4) & 0x1F) as u8
}

#[inline]
fn ascii_props(b: u8) -> u16 {
    let gc = if b.wrapping_sub(0x20) < 0x5F {
        GC_ANY
    } else if b == b'\n' {
        GC_LF
    } else if b == b'\r' {
        GC_CR
    } else {
        GC_CONTROL
    };
    let wc = match b {
        b'A'..=b'Z' | b'a'..=b'z' => WC_ALETTER,
        b'0'..=b'9' => WC_NUMERIC,
        b'_' => WC_EXTEND_NUM_LET,
        b'\'' => WC_SINGLE_QUOTE,
        b'"' => WC_DOUBLE_QUOTE,
        b'.' => WC_MID_NUM_LET,
        b':' => WC_MID_LETTER,
        b',' | b';' => WC_MID_NUM,
        b' ' => WC_WSEG_SPACE,
        b'\r' => WC_CR,
        b'\n' => WC_LF,
        0x0B | 0x0C => WC_NEWLINE,
        _ => WC_ANY,
    };
    (gc as u16) | ((wc as u16) << 4)
}

#[inline]
fn raw_props(c: char) -> u16 {
    let cp = c as u32;
    if cp < 0x80 {
        return ascii_props(cp as u8);
    }
    if cp < 0x20000 {
        if (0xAC00..=0xD7A3).contains(&cp) {
            return if (cp - 0xAC00).is_multiple_of(28) {
                PROP_HANGUL_LV
            } else {
                PROP_HANGUL_LVT
            };
        }
        let cp = cp as usize;
        let i1 = S1[cp >> 8] as usize;
        let i2 = S2[(i1 << 3) | ((cp >> 5) & 7)] as usize;
        let i3 = S3[i2 + ((cp >> 3) & 3)] as usize;
        let pid = LV[i3 + (cp & 7)] as usize;
        return PALETTE[pid];
    }
    if (0xE0000..=0xE0FFF).contains(&cp) {
        if cp == 0xE0001 {
            return PROP_P14_FORMAT;
        }
        if (0xE0020..=0xE007F).contains(&cp) || (0xE0100..=0xE01EF).contains(&cp) {
            return PROP_P14_EXTEND;
        }
        return PROP_P14_CONTROL;
    }
    0
}

// Returns `None` only if deciding the boundary requires pre-context before byte 0 (`!at_start`).
pub(crate) fn is_grapheme_boundary_in_chunk(s: &str, pos: usize, at_start: bool) -> Option<bool> {
    if pos == 0 {
        return if at_start { Some(true) } else { None };
    }
    if pos == s.len() {
        return Some(true);
    }
    if pos > s.len() || !s.is_char_boundary(pos) {
        return Some(false);
    }
    let bytes = s.as_bytes();
    let bb = bytes[pos - 1];
    let ba = bytes[pos];
    if (bb | ba) < 0x80 {
        return Some(!(bb == b'\r' && ba == b'\n'));
    }

    let ch_before = s[..pos].chars().next_back()?;
    let ch_after = s[pos..].chars().next()?;
    let gb = gcat(raw_props(ch_before));
    let ga = gcat(raw_props(ch_after));

    match (gb, ga) {
        (GC_CR, GC_LF) => Some(false),
        (GC_CONTROL | GC_CR | GC_LF, _) => Some(true),
        (_, GC_CONTROL | GC_CR | GC_LF) => Some(true),
        (GC_L, GC_L | GC_V | GC_LV | GC_LVT) => Some(false),
        (GC_LV | GC_V, GC_V | GC_T) => Some(false),
        (GC_LVT | GC_T, GC_T) => Some(false),
        (_, GC_EXTEND | GC_ZWJ | GC_SPACING_MARK) => Some(false),
        (GC_PREPEND, _) => Some(false),
        (_, GC_INCB_CONSONANT) => {
            let mut seen_linker = false;
            for ch in s[..pos].chars().rev() {
                let p = raw_props(ch);
                if (p & INCB_LINKER_BIT) != 0 {
                    seen_linker = true;
                } else if (p & INCB_EXTEND_BIT) != 0 {
                } else {
                    return Some(!(seen_linker && gcat(p) == GC_INCB_CONSONANT));
                }
            }
            if at_start { Some(true) } else { None }
        }
        (GC_ZWJ, GC_EXT_PICT) => {
            let before_zwj = pos - ch_before.len_utf8();
            for ch in s[..before_zwj].chars().rev() {
                match gcat(raw_props(ch)) {
                    GC_EXTEND => {}
                    GC_EXT_PICT => return Some(false),
                    _ => return Some(true),
                }
            }
            if at_start { Some(true) } else { None }
        }
        (GC_RI, GC_RI) => {
            let mut count = 0usize;
            for ch in s[..pos].chars().rev() {
                if gcat(raw_props(ch)) != GC_RI {
                    return Some(count.is_multiple_of(2));
                }
                count += 1;
            }
            if at_start { Some(count.is_multiple_of(2)) } else { None }
        }
        _ => Some(true),
    }
}

pub(crate) fn is_grapheme_boundary(s: &str, pos: usize) -> bool {
    if pos == 0 || pos == s.len() {
        return true;
    }
    if pos > s.len() || !s.is_char_boundary(pos) {
        return false;
    }
    is_grapheme_boundary_in_chunk(s, pos, true).unwrap_or(true)
}

pub(crate) fn next_grapheme_in_chunk(
    chunk: &str,
    rel: usize,
    at_start: bool,
    at_end: bool,
) -> Option<usize> {
    let len = chunk.len();
    let pos = chunk.floor_char_boundary(rel);
    if pos >= len {
        return if at_end { Some(len) } else { None };
    }
    let bytes = chunk.as_bytes();
    let b0 = bytes[pos];
    if b0 < 0x80 {
        if pos + 1 < len {
            let b1 = bytes[pos + 1];
            if b1 < 0x80 {
                return Some(if b0 == b'\r' && b1 == b'\n' {
                    pos + 2
                } else {
                    pos + 1
                });
            }
        } else {
            return if at_end { Some(len) } else { None };
        }
    }

    let first = chunk[pos..].chars().next()?;
    let mut cur = pos + first.len_utf8();
    while cur < len {
        if is_grapheme_boundary_in_chunk(chunk, cur, at_start)? {
            return Some(cur);
        }
        let next = chunk[cur..].chars().next()?;
        cur += next.len_utf8();
    }
    if at_end { Some(len) } else { None }
}

pub(crate) fn prev_grapheme_in_chunk(chunk: &str, rel: usize, at_start: bool) -> Option<usize> {
    let pos = chunk.floor_char_boundary(rel);
    if pos == 0 {
        return if at_start { Some(0) } else { None };
    }
    let bytes = chunk.as_bytes();
    if pos >= 2 {
        let b_last = bytes[pos - 1];
        let b_prev = bytes[pos - 2];
        if (b_last | b_prev) < 0x80 {
            if b_prev == b'\r' && b_last == b'\n' {
                return Some(pos - 2);
            }
            return Some(pos - 1);
        }
    }

    let last = chunk[..pos].chars().next_back()?;
    let mut cur = pos - last.len_utf8();
    while cur > 0 {
        if is_grapheme_boundary_in_chunk(chunk, cur, at_start)? {
            return Some(cur);
        }
        let prev = chunk[..cur].chars().next_back()?;
        cur -= prev.len_utf8();
    }
    if at_start { Some(0) } else { None }
}

pub(crate) fn next_grapheme_boundary(s: &str, pos: usize) -> usize {
    next_grapheme_in_chunk(s, pos, true, true).unwrap_or(s.len())
}

pub(crate) fn prev_grapheme_boundary(s: &str, pos: usize) -> usize {
    prev_grapheme_in_chunk(s, pos, true).unwrap_or(0)
}

pub(crate) fn snap_grapheme_floor(s: &str, pos: usize) -> usize {
    let p = s.floor_char_boundary(pos);
    if p == 0 || p == s.len() || is_grapheme_boundary(s, p) {
        p
    } else {
        prev_grapheme_boundary(s, p)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordState {
    Letter,
    HLetter,
    Numeric,
    Katakana,
    ExtendNumLet,
    RiOdd,
    RiEven,
    WSegSpace { clean: bool },
    AfterHebrewQuote,
    AfterMidLetter,
    AfterMidHLetter,
    AfterMidNum,
    Other,
}

#[inline]
fn word_state_from_cat(wc: u8) -> WordState {
    match wc {
        WC_ALETTER => WordState::Letter,
        WC_HEBREW_LETTER => WordState::HLetter,
        WC_NUMERIC => WordState::Numeric,
        WC_KATAKANA => WordState::Katakana,
        WC_EXTEND_NUM_LET => WordState::ExtendNumLet,
        WC_RI => WordState::RiOdd,
        WC_WSEG_SPACE => WordState::WSegSpace { clean: true },
        _ => WordState::Other,
    }
}

#[inline]
fn peek_next_non_fe(s: &str, from: usize) -> Option<u8> {
    for ch in s[from..].chars() {
        let wc = wcat(raw_props(ch));
        if wc != WC_EXTEND && wc != WC_FORMAT && wc != WC_ZWJ {
            return Some(wc);
        }
    }
    None
}

#[inline]
fn is_ascii_word_core(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(crate) struct WordBoundIndices<'a> {
    s: &'a str,
    pos: usize,
}

pub(crate) fn split_word_bound_indices(s: &str) -> WordBoundIndices<'_> {
    WordBoundIndices { s, pos: 0 }
}

impl<'a> Iterator for WordBoundIndices<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<(usize, &'a str)> {
        let len = self.s.len();
        let start = self.pos;
        if start >= len {
            return None;
        }

        let bytes = self.s.as_bytes();
        let b0 = bytes[start];
        if b0 < 0x80 {
            if is_ascii_word_core(b0) {
                let mut i = start + 1;
                while i < len && is_ascii_word_core(bytes[i]) {
                    i += 1;
                }
                if i == len
                    || (bytes[i] < 0x80
                        && !matches!(bytes[i], b'\'' | b'.' | b':' | b',' | b';'))
                {
                    self.pos = i;
                    return Some((start, &self.s[start..i]));
                }
            } else if b0 == b' ' {
                let mut i = start + 1;
                while i < len && bytes[i] == b' ' {
                    i += 1;
                }
                if i == len || bytes[i] < 0x80 {
                    self.pos = i;
                    return Some((start, &self.s[start..i]));
                }
            } else if b0 == b'\r' {
                let end = if start + 1 < len && bytes[start + 1] == b'\n' {
                    start + 2
                } else {
                    start + 1
                };
                self.pos = end;
                return Some((start, &self.s[start..end]));
            } else if b0 == b'\n'
                || b0 == 0x0B
                || b0 == 0x0C
                || start + 1 == len
                || bytes[start + 1] < 0x80
            {
                self.pos = start + 1;
                return Some((start, &self.s[start..start + 1]));
            }
        }

        let ch0 = self.s[start..].chars().next()?;
        let p0 = raw_props(ch0);
        let wc0 = wcat(p0);
        let mut cur = start + ch0.len_utf8();

        if wc0 == WC_CR {
            if cur < len && bytes[cur] == b'\n' {
                cur += 1;
            }
            self.pos = cur;
            return Some((start, &self.s[start..cur]));
        }
        if wc0 == WC_LF || wc0 == WC_NEWLINE {
            self.pos = cur;
            return Some((start, &self.s[start..cur]));
        }

        let mut state = word_state_from_cat(wc0);
        let mut prev_zwj = wc0 == WC_ZWJ;

        while cur < len {
            let ch = self.s[cur..].chars().next()?;
            let p = raw_props(ch);
            let wc = wcat(p);
            let next_cur = cur + ch.len_utf8();

            if wc == WC_CR || wc == WC_LF || wc == WC_NEWLINE {
                break;
            }
            if wc == WC_EXTEND || wc == WC_FORMAT || wc == WC_ZWJ {
                if let WordState::WSegSpace { clean } = &mut state {
                    *clean = false;
                }
                prev_zwj = wc == WC_ZWJ;
                cur = next_cur;
                continue;
            }
            if prev_zwj && gcat(p) == GC_EXT_PICT {
                state = word_state_from_cat(wc);
                prev_zwj = false;
                cur = next_cur;
                continue;
            }
            prev_zwj = false;

            let next_state = match (state, wc) {
                (WordState::WSegSpace { clean: true }, WC_WSEG_SPACE) => {
                    WordState::WSegSpace { clean: true }
                }
                (WordState::Letter | WordState::HLetter, WC_ALETTER) => WordState::Letter,
                (WordState::Letter | WordState::HLetter, WC_HEBREW_LETTER) => WordState::HLetter,
                (WordState::Letter | WordState::HLetter, WC_NUMERIC) => WordState::Numeric,
                (WordState::Letter | WordState::HLetter, WC_EXTEND_NUM_LET) => {
                    WordState::ExtendNumLet
                }
                (WordState::HLetter, WC_SINGLE_QUOTE) => WordState::AfterHebrewQuote,
                (WordState::HLetter, WC_DOUBLE_QUOTE) => {
                    if peek_next_non_fe(self.s, next_cur) == Some(WC_HEBREW_LETTER) {
                        WordState::AfterMidHLetter
                    } else {
                        break;
                    }
                }
                (
                    WordState::Letter | WordState::HLetter,
                    WC_MID_LETTER | WC_MID_NUM_LET | WC_SINGLE_QUOTE,
                ) => {
                    if matches!(
                        peek_next_non_fe(self.s, next_cur),
                        Some(WC_ALETTER | WC_HEBREW_LETTER)
                    ) {
                        WordState::AfterMidLetter
                    } else {
                        break;
                    }
                }
                (WordState::AfterHebrewQuote | WordState::AfterMidLetter, WC_ALETTER) => {
                    WordState::Letter
                }
                (
                    WordState::AfterHebrewQuote
                    | WordState::AfterMidLetter
                    | WordState::AfterMidHLetter,
                    WC_HEBREW_LETTER,
                ) => WordState::HLetter,
                (WordState::Numeric, WC_NUMERIC) => WordState::Numeric,
                (WordState::Numeric, WC_ALETTER) => WordState::Letter,
                (WordState::Numeric, WC_HEBREW_LETTER) => WordState::HLetter,
                (WordState::Numeric, WC_EXTEND_NUM_LET) => WordState::ExtendNumLet,
                (WordState::Numeric, WC_MID_NUM | WC_MID_NUM_LET | WC_SINGLE_QUOTE) => {
                    if peek_next_non_fe(self.s, next_cur) == Some(WC_NUMERIC) {
                        WordState::AfterMidNum
                    } else {
                        break;
                    }
                }
                (WordState::AfterMidNum, WC_NUMERIC) => WordState::Numeric,
                (WordState::Katakana, WC_KATAKANA) => WordState::Katakana,
                (WordState::Katakana, WC_EXTEND_NUM_LET) => WordState::ExtendNumLet,
                (WordState::ExtendNumLet, WC_EXTEND_NUM_LET) => WordState::ExtendNumLet,
                (WordState::ExtendNumLet, WC_ALETTER) => WordState::Letter,
                (WordState::ExtendNumLet, WC_HEBREW_LETTER) => WordState::HLetter,
                (WordState::ExtendNumLet, WC_NUMERIC) => WordState::Numeric,
                (WordState::ExtendNumLet, WC_KATAKANA) => WordState::Katakana,
                (WordState::RiOdd, WC_RI) => WordState::RiEven,
                _ => break,
            };
            state = next_state;
            cur = next_cur;
        }

        self.pos = cur;
        Some((start, &self.s[start..cur]))
    }
}

#[inline]
pub(super) fn is_horiz_ws(c: char) -> bool {
    c.is_whitespace() && !matches!(c, '\r' | '\n')
}

fn skip_horiz_ws_fwd(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b < 0x80 && (i + 1 == len || bytes[i + 1] < 0x80) {
            if matches!(b, b' ' | b'\t' | 0x0B | 0x0C) {
                i += 1;
                continue;
            }
            break;
        }
        let g_end = next_grapheme_boundary(s, i);
        if g_end == i || !s[i..g_end].chars().all(is_horiz_ws) {
            break;
        }
        i = g_end;
    }
    i
}

pub(crate) fn next_word_in_line(s: &str, pos: usize) -> usize {
    let len = s.len();
    let pos = s.floor_char_boundary(pos);
    if pos >= len {
        return len;
    }
    let ws_end = skip_horiz_ws_fwd(s, pos);
    if ws_end > pos {
        return ws_end;
    }
    let mut seg_end = len;
    for (i, seg) in split_word_bound_indices(s) {
        let end = i + seg.len();
        if pos >= i && pos < end {
            seg_end = end;
            break;
        }
    }
    skip_horiz_ws_fwd(s, seg_end)
}

pub(crate) fn prev_word_in_line(s: &str, pos: usize) -> usize {
    let pos = s.floor_char_boundary(pos);
    if pos == 0 {
        return 0;
    }
    let trimmed = s[..pos].trim_end_matches(is_horiz_ws).len();
    if trimmed == 0 {
        return 0;
    }
    let mut word_start = 0usize;
    for (i, seg) in split_word_bound_indices(s) {
        let end = i + seg.len();
        if trimmed > i && trimmed <= end {
            word_start = i;
            break;
        }
    }
    word_start
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grapheme_clusters_zwj_flags_gb9c_and_snap() {
        // ZWJ family emoji is a single extended grapheme cluster.
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        assert_eq!(next_grapheme_boundary(family, 0), family.len());
        assert_eq!(prev_grapheme_boundary(family, family.len()), 0);
        for (i, _) in family.char_indices().skip(1) {
            assert!(!is_grapheme_boundary(family, i));
            assert_eq!(snap_grapheme_floor(family, i), 0);
        }

        // Paired regional indicator flags split cleanly at 8-byte boundaries with pre-context.
        let flags = "\u{1F1FA}\u{1F1F8}\u{1F1FA}\u{1F1F8}";
        assert_eq!(flags.len(), 16);
        assert_eq!(next_grapheme_boundary(flags, 0), 8);
        assert_eq!(next_grapheme_boundary(flags, 4), 8);
        assert_eq!(next_grapheme_boundary(flags, 8), 16);
        assert_eq!(prev_grapheme_boundary(flags, 16), 8);
        assert_eq!(prev_grapheme_boundary(flags, 8), 0);
        assert_eq!(snap_grapheme_floor(flags, 4), 0);
        assert_eq!(snap_grapheme_floor(flags, 8), 8);
        assert_eq!(snap_grapheme_floor(flags, 12), 8);

        // GB9c Indic Conjunct Break: Devanagari क्ष (Ka + Virama + Ssa) is one cluster.
        let ksha = "\u{0915}\u{094D}\u{0937}";
        assert_eq!(next_grapheme_boundary(ksha, 0), ksha.len());
        assert_eq!(prev_grapheme_boundary(ksha, ksha.len()), 0);
        assert!(!is_grapheme_boundary(ksha, 3));
        assert!(!is_grapheme_boundary(ksha, 6));
        assert_eq!(snap_grapheme_floor(ksha, 3), 0);
        assert_eq!(snap_grapheme_floor(ksha, 6), 0);
    }

    #[test]
    fn word_boundaries_contractions_decimals_and_zwj_emoji() {
        fn words(s: &str) -> Vec<&str> {
            split_word_bound_indices(s).map(|(_, w)| w).collect()
        }
        assert_eq!(words("don't"), vec!["don't"]);
        assert_eq!(words("3.14"), vec!["3.14"]);
        assert_eq!(words("a.\u{200D}😀"), vec!["a", ".\u{200D}😀"]);
        assert_eq!(words("don't 3.14"), vec!["don't", " ", "3.14"]);
        assert_eq!(next_word_in_line("foo \u{0301}bar", 0), 3);
        assert_eq!(next_word_in_line("foo \u{0301}bar", 3), 6);
    }

    #[test]
    fn chunk_seam_returns_none_when_context_is_incomplete() {
        // Mid-flag slice without start context cannot decide RI parity.
        let mid_flags = "\u{1F1F8}\u{1F1FA}\u{1F1F8}";
        assert_eq!(next_grapheme_in_chunk(mid_flags, 0, false, true), None);

        // Mid-ZWJ slice without preceding ExtPict context returns None.
        let mid_zwj = "\u{200D}\u{1F469}";
        assert_eq!(next_grapheme_in_chunk(mid_zwj, 0, false, true), None);

        // Truncated end / start boundaries require neighboring chunk context.
        assert_eq!(next_grapheme_in_chunk("a", 0, true, false), None);
        assert_eq!(prev_grapheme_in_chunk("a", 1, false), None);
        assert_eq!(next_grapheme_in_chunk("ab", 0, true, false), Some(1));
        assert_eq!(prev_grapheme_in_chunk("ab", 2, false), Some(1));
    }
}
