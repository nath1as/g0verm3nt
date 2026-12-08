from records import make_record as R
import dataclasses
import hashlib


def norm(x):
    """Records as plain tuples, recursively, so results can be compared by value."""
    if dataclasses.is_dataclass(x) and not isinstance(x, type):
        return dataclasses.astuple(x)
    if isinstance(x, (list, tuple)):
        return type(x)(norm(i) for i in x)
    if isinstance(x, dict):
        return {norm(k): norm(v) for k, v in x.items()}
    return x


def digest(x):
    return hashlib.md5(repr(norm(x)).encode()).hexdigest()[:12]


DATA = [R(*t) for t in [('TO1000', 'Kit Hammer', 2, 5000, 'tools'), ('TO1037', 'Red Saw', 1, 120, 'toys'), ('FO1074', 'Kit Robot', 0, 999, 'food'), ('BO1111', 'Red Puzzle', -2, 5000, 'books'), ('GA1148', 'Old Bread', 1, 999, 'garden'), ('PA1185', 'Big Novel Deluxe Edition Plus', 57, 5000, 'paint'), ('PE1222', 'Red Spade', 1, 999, 'pets'), ('SP1259', 'Red Brush', 25, 50, 'sport'), ('BO1296', 'Red Leash', 57, 495, 'books'), ('GA1333', '', 2, 0, 'garden'), ('GA1370', 'Pro Drill', 1, 999, 'garden'), ('PA1407', 'Big Kite', 57, 120, 'paint'), ('TO1000', 'Mini Jam', 40, 5000, 'tools'), ('PA1481', 'New Atlas', 40, 2500, 'paint'), ('GA1518', 'Mini Pot', 2, 999, 'garden'), ('TO1555', 'Set Ball', 57, 9500, 'toys')]]
DATA2 = [R(*t) for t in [('TO1000', 'Kit Hammer', 2, 4800, 'tools'), ('FO1074', 'Kit Robot v2', 3, 899, 'food'), ('GA1148', 'Old Bread', 7, 999, 'garden'), ('PE1222', 'Red Spade v2', 10, 1099, 'pets'), ('BO1296', 'Red Leash', 69, 695, 'books'), ('TO9000', 'Extra Bread', 9, 1500, 'tools'), ('BO9100', 'Extra Novel', 9, 750, 'books'), ('PE9200', 'Extra Spade', 14, 300, 'pets'), ('TO9300', 'Extra Brush', 4, 1500, 'toys'), ('GA9400', 'Extra Leash', 9, 300, 'garden')]]
SELL_SKU = 'PA1185'
