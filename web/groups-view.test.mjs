import test from 'node:test';
import assert from 'node:assert/strict';
import { FACES, groupSummary } from './groups-view.js';

const person = (name) => ({ id: name, name, email: `${name.toLowerCase()}@x.test` });

test('groupSummary: kind, count, the first faces by name and how many more', () => {
  const members = ['Zed', 'Amy', 'Bob', 'Cy', 'Dee', 'Eve', 'Fay'].map(person);
  const summary = groupSummary({ name: 'All', site: null, member_count: 7 }, members);
  assert.equal(summary.kind, 'Organisation');
  assert.equal(summary.count, '7 members');
  assert.deepEqual(summary.faces.map((face) => face.name), ['Amy', 'Bob', 'Cy', 'Dee', 'Eve']);
  assert.equal(summary.faces.length, FACES);
  assert.equal(summary.more, 2);
  assert.equal(summary.empty, false);
  assert.deepEqual(members[0].name, 'Zed', 'the members given are not reordered');
});

test('groupSummary: a site group, one member, none, and members the viewer cannot see', () => {
  assert.equal(groupSummary({ site: { name: 'Sales' }, member_count: 1 }, [person('Amy')]).kind, 'Site: Sales');
  assert.equal(groupSummary({ member_count: 1 }, [person('Amy')]).count, '1 member');
  const none = groupSummary({ member_count: 0 }, []);
  assert.equal(none.count, 'No members');
  assert.equal(none.empty, true);
  const hidden = groupSummary({ member_count: 9 }, undefined);
  assert.deepEqual(hidden.faces, []);
  assert.equal(hidden.more, 9);
});
