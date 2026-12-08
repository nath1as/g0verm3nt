"""Check cases: (function, arguments, expected result), grouped in suites that run in order."""

SUITES = [
    ('wrap', [
        ('wrap_text', ('the quick brown fox jumps over the lazy dog', 10), ['the quick', 'brown fox', 'jumps over', 'the lazy', 'dog']),
        ('wrap_text', ('aaa bbb', 7), ['aaa bbb']),
        ('wrap_text', ('one', 3), ['one']),
        ('wrap_text', ('', 5), []),
        ('wrap_text', ('extraordinarily long word', 6), ['extraordinarily', 'long', 'word']),
        ('indent_block', (['a', '', 'b'], '> '), ['> a', '', '> b']),
    ]),
    ('csvline', [
        ('split_csv', ('a,b,c',), ['a', 'b', 'c']),
        ('split_csv', ('a,"b,c",d',), ['a', 'b,c', 'd']),
        ('split_csv', ('"say ""hi""",x',), ['say "hi"', 'x']),
        ('split_csv', ('',), ['']),
        ('split_csv', ('a,,c,',), ['a', '', 'c', '']),
        ('join_csv', (['a', 'b,c', 'd"e'],), 'a,"b,c","d""e"'),
    ]),
    ('versions', [
        ('compare_versions', ('1.2.3', '1.2.4'), -1),
        ('compare_versions', ('1.10', '1.9'), 1),
        ('compare_versions', ('2.0', '2.0.0'), 0),
        ('compare_versions', ('1.0.1', '1.0'), 1),
        ('newest', (['1.2', '1.10', '1.9.9'],), '1.10'),
        ('newest', (['3.0', '3.0.0'],), '3.0'),
    ]),
    ('ranges', [
        ('merge_ranges', ([(1, 3), (2, 6), (8, 10)],), [(1, 6), (8, 10)]),
        ('merge_ranges', ([(1, 3), (3, 5)],), [(1, 5)]),
        ('merge_ranges', ([(1, 2), (3, 4)],), [(1, 2), (3, 4)]),
        ('merge_ranges', ([(5, 7), (1, 2)],), [(1, 2), (5, 7)]),
        ('merge_ranges', ([],), []),
        ('covered', ([(1, 3), (3, 5), (10, 10)],), 6),
    ]),
    ('human', [
        ('human_size', (0,), '0 B'),
        ('human_size', (1023,), '1023 B'),
        ('human_size', (1024,), '1.0 KB'),
        ('human_size', (1536,), '1.5 KB'),
        ('human_size', (1048575,), '1.0 MB'),
        ('human_size', (5368709120,), '5.0 GB'),
    ]),
    ('dates', [
        ('days_in_month', (2023, 2), 28),
        ('days_in_month', (2024, 2), 29),
        ('days_in_month', (1900, 2), 28),
        ('days_in_month', (2000, 2), 29),
        ('days_in_month', (2024, 12), 31),
        ('day_of_year', (2024, 3, 1), 61),
    ]),
]
