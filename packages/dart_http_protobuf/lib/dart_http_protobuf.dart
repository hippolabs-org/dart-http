/// Buffered Protobuf messages for endpoints with an explicit binary contract.
library;

import 'dart:typed_data';

import 'package:dart_http_core/dart_http_core.dart';
import 'package:protobuf/protobuf.dart';

const protobufContentType = 'application/protobuf';

/// Supply the generated message factory, for example Batch.fromBuffer.
final class ProtobufBodyCodec<M extends GeneratedMessage> implements HttpBodyCodec<M> {
  const ProtobufBodyCodec(this.parse);
  final M Function(List<int>) parse;

  @override
  Uint8List encode(M value) => value.writeToBuffer();

  @override
  M decode(Uint8List bytes) {
    try {
      return parse(bytes);
    } on InvalidProtocolBufferException catch (_, stack) {
      Error.throwWithStackTrace(const FormatException('Invalid Protobuf message'), stack);
    }
  }
}

/// Explicit domain conversions avoid JSON maps. Reject invalid domain input
/// with FormatException so a route can distinguish it from a programming bug.
final class MappedProtobufCodec<T, M extends GeneratedMessage> implements HttpBodyCodec<T> {
  const MappedProtobufCodec({
    required this.message,
    required this.toMessage,
    required this.fromMessage,
  });
  final ProtobufBodyCodec<M> message;
  final M Function(T) toMessage;
  final T Function(M) fromMessage;

  @override
  Uint8List encode(T value) => message.encode(toMessage(value));

  @override
  T decode(Uint8List bytes) => fromMessage(message.decode(bytes));
}

/// One bounded binary request and one binary success. Failures stay JSON.
/// Pass ctx.req.bodyOrNull to read, including for a zero-byte message.
final class ProtobufEndpoint<I, O> {
  const ProtobufEndpoint({
    required this.input,
    required this.output,
    required this.maxBytes,
    this.status = 200,
  }) : assert(maxBytes > 0);

  final HttpBodyDecoder<I> input;
  final HttpBodyEncoder<O> output;
  final int maxBytes;
  final int status;

  static const invalid = ErrorResponse(status: 400, code: 'InvalidProtobuf');
  static const tooLarge = ErrorResponse(status: 413, code: 'ProtobufTooLarge');

  RequestBody get body => RequestBody.binary(contentType: protobufContentType, maxBytes: maxBytes);
  ResponseSpec get success => ResponseSpec.binary(status: status, contentType: protobufContentType);

  I read(Object? body) {
    if (body != null && body is! Uint8List) throw invalid;
    final bytes = body as Uint8List? ?? Uint8List(0);
    if (bytes.length > maxBytes) throw tooLarge;
    try {
      return input.decode(bytes);
    } on FormatException {
      throw invalid;
    }
  }

  RawResponse respond(O value) {
    final bytes = output.encode(value);
    return RawResponse.binary(
      status: status,
      contentType: protobufContentType,
      body: bytes is Uint8List ? bytes : Uint8List.fromList(bytes),
      headers: const [HttpHeader('X-Content-Type-Options', 'nosniff')],
    );
  }
}
