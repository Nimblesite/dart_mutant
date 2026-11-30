import 'package:test/test.dart';
import 'package:unique_mutants_project/flags.dart';

void main() {
  test('allSet is false when only the first flag is set', () {
    expect(allSet(true, false, false), isFalse);
  });

  test('allSet is false when only the last flag is set', () {
    expect(allSet(false, false, true), isFalse);
  });

  test('alwaysOn is true', () {
    expect(alwaysOn(), isTrue);
  });
}
