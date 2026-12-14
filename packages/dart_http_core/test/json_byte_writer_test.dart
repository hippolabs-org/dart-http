import 'dart:convert';
import 'dart:math';

import 'package:dart_http_core/dart_http_core.dart';
import 'package:test/test.dart';

void main() {
  test('matches SDK JSON bytes across UTF-16, escapes, key order and buffer growth', () {
    final random = Random(42);
    final cases = <Object?>[
      null,
      true,
      false,
      0,
      -12,
      1.0,
      -0.0,
      1e-12,
      1e80,
      '',
      String.fromCharCodes(List<int>.generate(65536, (i) => i)),
      {
        'ä"': [
          null,
          {'😀': 'x' * 65536},
          true,
        ],
      },
      for (var i = 0; i < 256; i++)
        String.fromCharCodes(
          List<int>.generate(random.nextInt(1024), (_) => random.nextInt(65536)),
        ),
    ];
    for (final value in cases) {
      final writer = DartHttpJsonByteWriter()..value(value);
      expect(writer.finish(), utf8.encode(jsonEncode(value)));
    }
  });

  test('checks cycles by identity and allows shared subtrees', () {
    final node = <Object?>[1];
    final writer = DartHttpJsonByteWriter()..value([node, node]);
    expect(utf8.decode(writer.finish()), '[[1],[1]]');
    node.add({'node': node});
    expect(() => DartHttpJsonByteWriter().value(node), throwsA(isA<JsonCyclicError>()));
    for (final invalid in <Object>[
      double.nan,
      double.infinity,
      {1: 'value'},
    ]) {
      expect(
        () => DartHttpJsonByteWriter().value(invalid),
        throwsA(isA<JsonUnsupportedObjectError>()),
      );
    }
  });
}
