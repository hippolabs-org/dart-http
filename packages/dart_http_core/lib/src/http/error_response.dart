import 'package:json_schema/json_schema.dart';

import 'raw_response.dart';

/// Declares one documented error response for a route.
/// Throw a declared code-only response from a typed handler, or use [respond]
/// to return a JSON envelope with additional fields.
final class ErrorResponse implements Exception {
  const ErrorResponse({required this.status, this.code, this.schema});

  /// Optional schema of the complete JSON error envelope, including code.
  final JsonSchema? schema;

  /// Use the same status and discriminator on both sides of the wire.
  RawResponse respond([Map<String, Object?> fields = const <String, Object?>{}]) {
    if (fields.containsKey('code')) throw ArgumentError('The contract owns the error code.');
    return RawResponse.json(status: status, body: {'code': ?code, ...fields});
  }

  /// The HTTP status code returned for the error.
  final int status;

  /// Optional stable application-level error code.
  final String? code;

  /// Convenience helper for a `401 Unauthorized` response.
  static ErrorResponse unauthorized({String? code}) {
    return ErrorResponse(status: 401, code: code);
  }

  /// Convenience helper for a `404 Not Found` response.
  static ErrorResponse notFound({String? code}) {
    return ErrorResponse(status: 404, code: code);
  }

  /// Convenience helper for a `409 Conflict` response.
  static ErrorResponse conflict({String? code}) {
    return ErrorResponse(status: 409, code: code);
  }
}
