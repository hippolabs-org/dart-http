import 'dart:convert';

import 'package:dart_http_core/dart_http_core.dart';
import 'package:test/test.dart';

final class _Row {
  const _Row(this.id);
  final int id;

  static _Row decode(Object? value) => _Row(readJsonObject(value)['id']! as int);
}

void main() {
  const rows = JsonListBodyDecoder<_Row>(_Row.decode);

  test('converts typed items in order into a fixed-length list', () {
    final result = rows.decode(utf8.encode('[{"id":2},{"id":1}]'));
    expect(result.map((row) => row.id), [2, 1]);
    expect(() => result.add(const _Row(3)), throwsUnsupportedError);
    expect(rows.decode(utf8.encode('[]')), isEmpty);
  });

  test('accepts a map reader and preserves UTF-8 data', () {
    const maps = JsonListBodyDecoder<Map<String, Object?>>(readJsonObject);
    expect(maps.decode(utf8.encode('[{"name":"Köln"}]')).single['name'], 'Köln');
  });

  test('propagates parse, list shape and item errors', () {
    expect(() => rows.decode(utf8.encode('[')), throwsFormatException);
    for (final body in ['', 'null', '{}', '[{"id":"invalid"}]']) {
      expect(() => rows.decode(utf8.encode(body)), throwsA(isA<TypeError>()));
    }
  });
}
