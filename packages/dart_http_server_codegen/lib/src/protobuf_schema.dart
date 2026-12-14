import 'package:json_schema/json_schema.dart';

/// The JSON contract owns field names and types. Assign tags once and move
/// removed names and numbers to [reserved] before regenerating.
final class ProtobufMessageSchema {
  const ProtobufMessageSchema({required this.schema, required this.tags, this.reserved = const {}});
  final JsonObjectSchema schema;
  final Map<String, int> tags;
  final Map<String, int> reserved;
}

final _identifier = RegExp(r'^[A-Za-z][A-Za-z0-9_]*$');

/// Emit a deterministic proto3 file for a set of closed, named objects.
/// Optional lists use a wrapper to distinguish absence from an empty list.
String generateProtobufSchema(String package, List<ProtobufMessageSchema> messages) {
  if (!package.split('.').every(_identifier.hasMatch) || messages.isEmpty) {
    throw ArgumentError('Expected a package name and at least one message');
  }
  final names = <String>{};
  for (final message in messages) {
    final id = message.schema.id;
    if (id == null ||
        !_identifier.hasMatch(id) ||
        !names.add(id) ||
        message.schema.additionalProperties != false) {
      throw ArgumentError('Expected a unique named closed object: $id');
    }
  }

  String scalar(JsonSchema field) => switch (field) {
    JsonStringSchema() => 'string',
    JsonIntegerSchema() => 'int64',
    JsonNumberSchema() => 'double',
    JsonBooleanSchema() => 'bool',
    JsonReferenceSchema(:final ref)
        when ref.startsWith('#/components/schemas/') &&
            names.contains(ref.substring('#/components/schemas/'.length)) =>
      ref.substring('#/components/schemas/'.length),
    _ => throw ArgumentError('Unsupported Protobuf type: ${field.runtimeType}'),
  };

  final out = StringBuffer('syntax = "proto3";\n\npackage $package;\n');
  for (final message in messages) {
    final schema = message.schema;
    if (message.tags.length != schema.properties.length ||
        !message.tags.keys.every(schema.properties.containsKey) ||
        !schema.required.every(message.tags.containsKey)) {
      throw ArgumentError('Tag every property of ${schema.id} exactly once');
    }
    final used = <int>{};
    final fields = <String>{};
    final reserved = message.reserved.entries.toList()..sort((a, b) => a.value.compareTo(b.value));
    final active = message.tags.entries.toList()..sort((a, b) => a.value.compareTo(b.value));
    for (final entry in [...reserved, ...active]) {
      final tag = entry.value;
      if (!_identifier.hasMatch(entry.key) ||
          !fields.add(entry.key) ||
          !used.add(tag) ||
          tag < 1 ||
          tag > 536870911 ||
          (tag >= 19000 && tag <= 19999)) {
        throw ArgumentError('Invalid or reused field ${entry.key} = $tag');
      }
    }
    out.writeln('\nmessage ${schema.id} {');
    for (final entry in reserved) {
      out.writeln('  reserved ${entry.value};\n  reserved "${entry.key}";');
    }
    for (final entry in active) {
      final key = entry.key;
      final field = schema.properties[key]!;
      final String type;
      if (field is JsonArraySchema) {
        final item = field.items;
        if (item == null || item.nullable) throw ArgumentError('Unsupported array items for $key');
        final element = scalar(item);
        if (schema.required.contains(key) && !field.nullable) {
          type = 'repeated $element';
        } else {
          type = 'ListField${entry.value}';
          if (names.contains(type) || fields.contains(type)) {
            throw ArgumentError('Reserved wrapper name $type');
          }
          out.writeln('  message $type { repeated $element values = 1; }');
        }
      } else {
        type = 'optional ${scalar(field)}';
      }
      out.writeln('  $type $key = ${entry.value};');
    }
    out.writeln('}');
  }
  return out.toString();
}
