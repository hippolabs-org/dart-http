import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:dart_http_server_runtime/dart_http_server_runtime.dart';
import 'package:test/test.dart';

void main() {
  late DartHttpServer server;
  late HttpClient client;

  setUpAll(() async {
    final app = DartHttp<Object>(
      services: Object.new,
      middlewares: [RustMiddleware.bodyLimit(maxBytes: 16)],
    );
    RawResponse describe(RequestContext<Object> ctx) {
      final bytes = ctx.req.nativeBody?.copyBytes() ?? ctx.req.bodyOrNull as List<int>? ?? [];
      return RawResponse.text(
        status: 200,
        body: '${ctx.req.header('content-type')} ${bytes.length}',
      );
    }

    app
      ..post(
        '/exact',
        options: const RouteOptions(body: RequestBody.binary(contentType: 'application/fhir+json')),
        handler: describe,
      )
      ..post(
        '/any',
        options: const RouteOptions(
          body: RequestBody.binary(
            contentType: 'application/fhir+json',
            additionalContentTypes: ['*/*'],
            maxBytes: 64,
          ),
        ),
        handler: describe,
      )
      ..post(
        '/images',
        options: const RouteOptions(
          body: RequestBody.binary(contentType: 'image/png', additionalContentTypes: ['image/*']),
        ),
        handler: describe,
      )
      ..post(
        '/stream',
        options: const RouteOptions(
          body: RequestBody.binaryStream(additionalContentTypes: ['*/*'], maxBytes: 64),
        ),
        handler: (ctx) => NativeBinaryStreamResponse(
          body: ctx.req.nativeBodyStream!.takeNative(),
          contentType: 'application/octet-stream',
          contentLength: ctx.req.nativeBodyStream!.contentLength,
        ),
      );
    server = await app.listen(port: 0);
    client = HttpClient();
  });

  tearDownAll(() async {
    client.close(force: true);
    await server.close();
  });

  Future<(int, String)> post(
    String path,
    String? contentType,
    List<int> body, {
    bool chunked = false,
  }) async {
    final request = await client.post('127.0.0.1', server.port, path);
    if (contentType != null) request.headers.set('content-type', contentType);
    if (chunked) {
      request.headers.chunkedTransferEncoding = true;
    } else {
      request.contentLength = body.length;
    }
    request.add(body);
    final response = await request.close();
    return (response.statusCode, await utf8.decodeStream(response));
  }

  /// An oversized upload is refused with 413; the server may also close the
  /// connection before the client has written every byte.
  Future<void> expectTooLarge(String path, int length, {bool chunked = false}) async {
    final fresh = HttpClient();
    addTearDown(() => fresh.close(force: true));
    try {
      final request = await fresh.post('127.0.0.1', server.port, path);
      request.headers.set('content-type', 'application/pdf');
      if (chunked) {
        request.headers.chunkedTransferEncoding = true;
      } else {
        request.contentLength = length;
      }
      request.add(Uint8List(length));
      final response = await request.close();
      await response.drain<void>();
      expect(response.statusCode, 413);
    } on SocketException {
      // Closed while the body was still being written.
    } on HttpException {
      // Reset while the body was still being written.
    }
  }

  final pdf = Uint8List.fromList([0x25, 0x50, 0x44, 0x46, 0xff, 0x00]);

  test('an exact content type rejects other types', () async {
    expect(await post('/exact', 'application/fhir+json', utf8.encode('{}')), (
      200,
      'application/fhir+json 2',
    ));
    final (status, body) = await post('/exact', 'application/pdf', pdf);
    expect(status, 415);
    expect(body, 'Expected application/fhir+json');
  });

  test('a */* range accepts any non-UTF-8 upload, but not a missing type', () async {
    expect(await post('/any', 'application/pdf', pdf), (200, 'application/pdf 6'));
    expect(await post('/any', 'application/fhir+json; fhirVersion=5.0', utf8.encode('{}')), (
      200,
      'application/fhir+json; fhirVersion=5.0 2',
    ));
    expect((await post('/any', null, pdf)).$1, 415);
  });

  test('a type/* range accepts only that type', () async {
    expect((await post('/images', 'image/jpeg', pdf)).$1, 200);
    final (status, body) = await post('/images', 'application/pdf', pdf);
    expect(status, 415);
    expect(body, 'Expected image/png, image/*');
  });

  test('a route limit replaces the server-wide limit', () async {
    final medium = Uint8List(40);
    await expectTooLarge('/exact', 40);
    expect(await post('/any', 'application/pdf', medium), (200, 'application/pdf 40'));
    await expectTooLarge('/any', 65);
    await expectTooLarge('/any', 65, chunked: true);
  });

  test('a streamed body honors the route limit and content types', () async {
    final (ok, _) = await post('/stream', 'application/pdf', Uint8List(40));
    expect(ok, 200);
    await expectTooLarge('/stream', 65);
    await expectTooLarge('/stream', 65, chunked: true);
  });
}
