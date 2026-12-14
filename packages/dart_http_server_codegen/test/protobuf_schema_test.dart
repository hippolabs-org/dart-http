import 'package:dart_http_server_codegen/dart_http_server_codegen.dart';
import 'package:json_schema/json_schema.dart';
import 'package:test/test.dart';

const _batch = JsonObjectSchema(
  id: 'Batch',
  additionalProperties: false,
  properties: {
    'enabled': JsonSchema.boolean(),
    'names': JsonSchema.array(items: JsonSchema.string()),
  },
);
String generate(Map<String, int> tags, {Map<String, int> reserved = const {}}) =>
    generateProtobufSchema('test.v1', [
      ProtobufMessageSchema(schema: _batch, tags: tags, reserved: reserved),
    ]);

void main() {
  test('tags control ordering, presence and reserved field slots', () {
    final source = generate({'names': 1, 'enabled': 2}, reserved: {'old': 4});
    expect(source, generate({'enabled': 2, 'names': 1}, reserved: {'old': 4}));
    expect(source, contains('reserved 4;'));
    expect(source, contains('reserved "old";'));
    expect(source, contains('ListField1 names = 1;'));
    expect(source, contains('optional bool enabled = 2;'));
  });
  test('rejects invalid numbers, missing fields, reuse and unsupported types', () {
    for (final n in [-1, 0, 2, 19000, 19999, 536870912]) {
      expect(() => generate({'names': n, 'enabled': 2}), throwsArgumentError);
    }
    expect(() => generate({'enabled': 2}), throwsArgumentError);
    expect(() => generate({'enabled': 2, 'other': 1}), throwsArgumentError);
    expect(() => generate({'names': 1, 'enabled': 2}, reserved: {'old': 2}), throwsArgumentError);
    expect(() => generate({'names': 1, 'enabled': 2}, reserved: {'names': 3}), throwsArgumentError);
    expect(
      () => generateProtobufSchema('a', const [
        ProtobufMessageSchema(
          schema: JsonObjectSchema(
            id: 'Object',
            additionalProperties: false,
            properties: {'field': JsonSchema.array(items: JsonSchema.integer(nullable: true))},
          ),
          tags: {'field': 1},
        ),
      ]),
      throwsArgumentError,
    );
  });
}
