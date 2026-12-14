import 'dart:convert';
import 'dart:typed_data';

/// Converts a buffered request body directly to wire bytes.
abstract interface class HttpBodyEncoder<T> {
  List<int> encode(T value);
}

/// Converts a buffered success response from wire bytes.
abstract interface class HttpBodyDecoder<T> {
  T decode(Uint8List bytes);
}

/// A reusable pair of independently selectable wire converters.
/// Media types stay on the endpoint so vendor types can share converters.
abstract interface class HttpBodyCodec<T> implements HttpBodyEncoder<T>, HttpBodyDecoder<T> {
  const factory HttpBodyCodec({
    required HttpBodyEncoder<T> encoder,
    required HttpBodyDecoder<T> decoder,
  }) = _PairedBodyCodec<T>;
}

final class _PairedBodyCodec<T> implements HttpBodyCodec<T> {
  const _PairedBodyCodec({required this.encoder, required this.decoder});

  final HttpBodyEncoder<T> encoder;
  final HttpBodyDecoder<T> decoder;

  @override
  List<int> encode(T value) => encoder.encode(value);

  @override
  T decode(Uint8List bytes) => decoder.decode(bytes);
}

/// Encodes the model's JSON representation without an intermediate String.
final class JsonBodyEncoder<T> implements HttpBodyEncoder<T> {
  const JsonBodyEncoder({this.encoder});

  final Object? Function(T value)? encoder;
  static final _utf8 = JsonUtf8Encoder();

  @override
  List<int> encode(T value) {
    final convert = encoder;
    return _utf8.convert(convert == null ? value : convert(value));
  }
}

/// Preserves the client's empty-body and UTF-8 handling before model decoding.
final class JsonBodyDecoder<T> implements HttpBodyDecoder<T> {
  const JsonBodyDecoder({this.decoder});

  final T Function(Object? value)? decoder;
  static final _utf8 = const Utf8Decoder(allowMalformed: true).fuse(const JsonDecoder());

  @override
  T decode(Uint8List bytes) {
    final value = bytes.isEmpty ? null : _utf8.convert(bytes);
    final convert = decoder;
    return convert == null ? value as T : convert(value);
  }
}

/// Recognizes JSON and structured JSON media types, including parameters.
bool isJsonBodyContentType(String value) {
  if (value == 'application/json' || value == 'application/json; charset=utf-8') return true;
  final separator = value.indexOf(';');
  final mime = (separator < 0 ? value : value.substring(0, separator)).trim().toLowerCase();
  return mime == 'application/json' || (mime.startsWith('application/') && mime.endsWith('+json'));
}
