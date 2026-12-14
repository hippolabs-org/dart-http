import 'dart:convert';
import 'dart:typed_data';

/// Per-request output for generated JSON codecs. No shared mutable buffers.
/// [finish] returns a view into this writer's buffer. Do not reuse the writer.
final class DartHttpJsonByteWriter {
  Uint8List _bytes = Uint8List(256);
  int _length = 0;
  List<Object>? _ancestors;

  Uint8List finish() => Uint8List.sublistView(_bytes, 0, _length);

  void _reserve(int count) {
    final required = _length + count;
    if (required <= _bytes.length) return;
    final doubled = _bytes.length * 2;
    _bytes = Uint8List(required > doubled ? required : doubled)..setRange(0, _length, _bytes);
  }

  /// A generated delimiter or other known single ASCII byte.
  void byte(int value) {
    if (_length == _bytes.length) _reserve(1);
    _bytes[_length++] = value;
  }

  /// A pre-escaped, printable ASCII fragment generated from a schema.
  void ascii(String value) {
    _reserve(value.length);
    for (var i = 0; i < value.length; i++) {
      _bytes[_length++] = value.codeUnitAt(i);
    }
  }

  void _unicodeEscape(int unit) {
    const digits = '0123456789abcdef';
    ascii(r'\u');
    for (var shift = 12; shift >= 0; shift -= 4) {
      byte(digits.codeUnitAt((unit >> shift) & 15));
    }
  }

  void string(String value) {
    _reserve(value.length + 2);
    byte(34);
    for (var i = 0; i < value.length; i++) {
      final unit = value.codeUnitAt(i);
      if (unit == 34 || unit == 92) {
        byte(92);
        byte(unit);
      } else if (unit < 32) {
        final short = switch (unit) {
          8 => 98,
          9 => 116,
          10 => 110,
          12 => 102,
          13 => 114,
          _ => 0,
        };
        if (short == 0) {
          _unicodeEscape(unit);
        } else {
          byte(92);
          byte(short);
        }
      } else if (unit < 128) {
        byte(unit);
      } else if (unit < 0x800) {
        byte(0xc0 | (unit >> 6));
        byte(0x80 | (unit & 63));
      } else if (unit >= 0xd800 && unit <= 0xdfff) {
        final next = i + 1 < value.length ? value.codeUnitAt(i + 1) : 0;
        if (unit >= 0xdc00 || next < 0xdc00 || next > 0xdfff) {
          _unicodeEscape(unit);
        } else {
          final point = 0x10000 + ((unit - 0xd800) << 10) + next - 0xdc00;
          byte(0xf0 | (point >> 18));
          byte(0x80 | ((point >> 12) & 63));
          byte(0x80 | ((point >> 6) & 63));
          byte(0x80 | (point & 63));
          i++;
        }
      } else {
        byte(0xe0 | (unit >> 12));
        byte(0x80 | ((unit >> 6) & 63));
        byte(0x80 | (unit & 63));
      }
    }
    byte(34);
  }

  /// Handles open schema fields without materializing another map or list.
  void value(Object? item) {
    if (item == null) {
      ascii('null');
    } else if (item is String) {
      string(item);
    } else if (item is bool) {
      ascii(item ? 'true' : 'false');
    } else if (item is num) {
      if (!item.isFinite) throw JsonUnsupportedObjectError(item);
      ascii(item.toString());
    } else if (item is List || item is Map) {
      final stack = _ancestors ??= <Object>[];
      for (final parent in stack) {
        if (identical(parent, item)) throw JsonCyclicError(item);
      }
      stack.add(item);
      if (item is List) {
        byte(91);
        for (var i = 0; i < item.length; i++) {
          if (i != 0) byte(44);
          value(item[i]);
        }
        byte(93);
      } else {
        byte(123);
        var first = true;
        (item as Map).forEach((key, child) {
          if (key is! String) throw JsonUnsupportedObjectError(item);
          if (!first) byte(44);
          first = false;
          string(key);
          byte(58);
          value(child);
        });
        byte(125);
      }
      stack.removeLast();
    } else {
      // Preserve the SDK's toJson contract and failure behavior for custom objects.
      final encoded = _fallback.convert(item);
      _reserve(encoded.length);
      _bytes.setAll(_length, encoded);
      _length += encoded.length;
    }
  }

  static final _fallback = JsonUtf8Encoder();
}
