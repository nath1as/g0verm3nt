import unittest
import loader as m
from fixtures import DATA, DATA2, SELL_SKU, digest


class Test_loader(unittest.TestCase):
    def test_clamp_quantity(self):
        self.assertEqual(digest(m.clamp_quantity(DATA, 0, 30)), '792c109366d3')

    def test_drop_empty(self):
        self.assertEqual(digest(m.drop_empty(DATA)), '6e96daa2e31a')

    def test_parse_pipe(self):
        self.assertEqual(digest(m.parse_pipe('AB1234|Red Hammer|12|1999|tools')), '36ca50bb1bb8')

    def test_parse_tab(self):
        self.assertEqual(digest(m.parse_tab('AB1234\tRed Hammer\t12\t1999\ttools')), '36ca50bb1bb8')

    def test_parse_comma(self):
        self.assertEqual(digest(m.parse_comma('AB1234,Red Hammer,12,1999,tools')), '36ca50bb1bb8')

    def test_parse_colon(self):
        self.assertEqual(digest(m.parse_colon('AB1234:Red Hammer:12:1999:tools')), '36ca50bb1bb8')

    def test_parse_semi(self):
        self.assertEqual(digest(m.parse_semi('tools;AB1234;Red Hammer;12;1999')), '36ca50bb1bb8')

    def test_parse_dash(self):
        self.assertEqual(digest(m.parse_dash('Red Hammer~AB1234~tools~1999~12')), '36ca50bb1bb8')

    def test_parse_hash(self):
        self.assertEqual(digest(m.parse_hash('AB1234#tools#Red Hammer#12#1999')), '36ca50bb1bb8')

    def test_parse_amp(self):
        self.assertEqual(digest(m.parse_amp('AB1234&Red Hammer&1999&12&tools')), '36ca50bb1bb8')

    def test_to_line_pipe(self):
        self.assertEqual(digest(m.to_line_pipe(DATA[1])), 'add99445d484')

    def test_to_line_tab(self):
        self.assertEqual(digest(m.to_line_tab(DATA[1])), '5a43be7d1826')

    def test_to_line_comma(self):
        self.assertEqual(digest(m.to_line_comma(DATA[1])), 'cd0166b23fff')

    def test_to_line_colon(self):
        self.assertEqual(digest(m.to_line_colon(DATA[1])), '361e45c29cc3')

    def test_to_line_semi(self):
        self.assertEqual(digest(m.to_line_semi(DATA[1])), '6c7ea31858c3')

    def test_to_line_dash(self):
        self.assertEqual(digest(m.to_line_dash(DATA[1])), 'cff37b143ee5')

    def test_to_line_hash(self):
        self.assertEqual(digest(m.to_line_hash(DATA[1])), 'e2554bc86e28')

    def test_to_line_amp(self):
        self.assertEqual(digest(m.to_line_amp(DATA[1])), '91dfb0bd5142')

    def test_load_pipe(self):
        self.assertEqual(digest(m.load_pipe(['', 'AB1234|Red Hammer|3|100|tools'])), '67eb000aae35')

    def test_load_comma(self):
        self.assertEqual(digest(m.load_comma(['', 'AB1234,Red Hammer,3,100,tools'])), '67eb000aae35')

    def test_load_colon(self):
        self.assertEqual(digest(m.load_colon(['', 'AB1234:Red Hammer:3:100:tools'])), '67eb000aae35')

    def test_dump_pipe(self):
        self.assertEqual(digest(m.dump_pipe(DATA)), '273fb0ca7b38')

    def test_dump_tab(self):
        self.assertEqual(digest(m.dump_tab(DATA)), 'a5cd9a945d8c')

    def test_dump_comma(self):
        self.assertEqual(digest(m.dump_comma(DATA)), 'c3c945a32fa2')

    def test_dump_colon(self):
        self.assertEqual(digest(m.dump_colon(DATA)), 'f8250691a8cb')

    def test_dump_semi(self):
        self.assertEqual(digest(m.dump_semi(DATA)), '57e124689eb9')

    def test_dump_dash(self):
        self.assertEqual(digest(m.dump_dash(DATA)), '0135e60518a7')

    def test_dump_hash(self):
        self.assertEqual(digest(m.dump_hash(DATA)), '47c4b16a0140')

    def test_dump_amp(self):
        self.assertEqual(digest(m.dump_amp(DATA)), '364b795cb456')

    def test_roundtrip_pipe(self):
        self.assertEqual(digest(m.roundtrip_pipe(DATA)), '825c6a3fb61d')

    def test_roundtrip_tab(self):
        self.assertEqual(digest(m.roundtrip_tab(DATA)), '825c6a3fb61d')

    def test_roundtrip_comma(self):
        self.assertEqual(digest(m.roundtrip_comma(DATA)), '825c6a3fb61d')

    def test_roundtrip_colon(self):
        self.assertEqual(digest(m.roundtrip_colon(DATA)), '825c6a3fb61d')


if __name__ == '__main__':
    unittest.main()
