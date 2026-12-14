import 'dart:async';
import 'dart:convert';

import 'dart_http_client.dart';

/// Coarse categories for handling failures across endpoints. Prefer the
/// original typed error for endpoint-specific recovery.
enum DartHttpFailureKind {
  canceled,
  timeout,
  connection,
  authentication,
  forbidden,
  rateLimited,
  unavailable,
  invalidResponse,
  unexpected;

  static DartHttpFailureKind from(Object? failure) => switch (failure) {
    DartHttpCanceledException() => canceled,
    TimeoutException() => timeout,
    DartHttpTransportException() => connection,
    DartHttpDecodingException() => invalidResponse,
    DartHttpClientError() => fromStatus(failure.status, error: failure),
    _ => unexpected,
  };

  static DartHttpFailureKind fromStatus(int status, {DartHttpClientError? error}) =>
      switch (status) {
        401 => authentication,
        403 => forbidden,
        408 || 504 => timeout,
        429 => rateLimited,
        >= 500 && < 600 => unavailable,
        _ when error != null && (error.malformed || error.truncated) => invalidResponse,
        _ => unexpected,
      };
}

/// Opt in only for transports that still return text or nested error envelopes.
/// This never promotes a wire discriminator to a documented error.
extension DartHttpErrorDiagnostics on DartHttpClientError {
  String? get compatibilityCode {
    if (malformed || truncated) return null;
    return wireCode ??
        code ??
        switch (body) {
          {'error': {'code': final String nested}} => nested,
          final String text => legacyHttpErrorCode(text),
          _ => null,
        };
  }
}

/// Reads a legacy JSON envelope without interpreting arbitrary server messages.
String? legacyHttpErrorCode(String? text) {
  if (text == null || text.isEmpty) return null;
  try {
    return switch (jsonDecode(text)) {
      {'code': final String code} || {'error': {'code': final String code}} => code,
      _ => null,
    };
  } on FormatException {
    return null;
  }
}
