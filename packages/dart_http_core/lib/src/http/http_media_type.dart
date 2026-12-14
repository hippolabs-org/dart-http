/// A view over a Content-Type header. [value] preserves parameters and casing.
/// Use [matches] for exact type/subtype matching, never for Accept ranges.
extension type const HttpMediaType(String value) {
  static const json = HttpMediaType('application/json');
  static const protobuf = HttpMediaType('application/protobuf');
  static const binary = HttpMediaType('application/octet-stream');
  static const text = HttpMediaType('text/plain');
  static const multipart = HttpMediaType('multipart/form-data');
  static const form = HttpMediaType('application/x-www-form-urlencoded');
  static const eventStream = HttpMediaType('text/event-stream');

  /// Lowercase type/subtype for keys such as OpenAPI content entries.
  String get essence {
    final (start, end) = _bounds;
    return value.substring(start, end).toLowerCase();
  }

  /// Ignore parameters, HTTP whitespace and ASCII case without allocating
  /// split lists or lowercased strings. Empty header values never match.
  bool matches(HttpMediaType other) {
    final (start, end) = _bounds;
    if (start == end) return false;
    if (value == other.value) return true;
    final (otherStart, otherEnd) = other._bounds;
    return end - start == otherEnd - otherStart &&
        _equalAscii(value, start, other.value, otherStart, end - start);
  }

  bool get isJson {
    if (value == json.value || value == 'application/json; charset=utf-8') {
      return true;
    }
    final (start, end) = _bounds;
    if (_is(start, end, json)) return true;
    final slash = value.indexOf('/', start);
    const suffix = '+json';
    final offset = end - suffix.length;
    return slash > start &&
        slash + 1 < offset &&
        _equalAscii(value, offset, suffix, 0, suffix.length);
  }

  bool get isText => matches(text);
  bool get isMultipart => matches(multipart);
  bool get isForm => matches(form);
  bool get isEventStream => matches(eventStream);

  /// Built-in byte formats for operations without an explicit codec.
  bool get isBinary {
    final (start, end) = _bounds;
    if (_is(start, end, binary) || _is(start, end, protobuf)) return true;
    return end - start > 6 &&
        (_equalAscii(value, start, 'audio/', 0, 6) ||
            _equalAscii(value, start, 'image/', 0, 6) ||
            _equalAscii(value, start, 'video/', 0, 6));
  }

  // Known constants have no parameters or whitespace.
  bool _is(int start, int end, HttpMediaType type) =>
      end - start == type.value.length && _equalAscii(value, start, type.value, 0, end - start);

  (int, int) get _bounds {
    var start = 0;
    var end = value.indexOf(';');
    if (end < 0) end = value.length;
    while (start < end && _isWhitespace(value.codeUnitAt(start))) {
      start++;
    }
    while (end > start && _isWhitespace(value.codeUnitAt(end - 1))) {
      end--;
    }
    return (start, end);
  }
}

bool _isWhitespace(int unit) => unit == 32 || unit == 9;

bool _equalAscii(String a, int startA, String b, int startB, int length) {
  for (var i = 0; i < length; i++) {
    final x = a.codeUnitAt(startA + i);
    final y = b.codeUnitAt(startB + i);
    if (x != y && _lower(x) != _lower(y)) return false;
  }
  return true;
}

int _lower(int unit) => unit >= 65 && unit <= 90 ? unit + 32 : unit;
