import test from 'node:test';
import assert from 'node:assert/strict';
import { FACES, GROUP_VIEWS, groupSummary, groupViewCounts, groupViewOf, groupsCsv } from './groups-view.js';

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

test('group views count organisation, site and empty groups', () => {
  const groups = [{ name: 'Staff', member_count: 4 }, { name: 'Eng owners', site: { name: 'Eng' }, member_count: 0 }, { name: 'Eng members', site: { name: 'Eng' }, member_count: 2 }];
  assert.deepEqual(groupViewCounts(groups), { all: 3, organisation: 1, site: 2, empty: 1 });
  assert.equal(groupViewOf('nope').key, 'all');
  assert.equal(new Set(GROUP_VIEWS.map((v) => v.key)).size, GROUP_VIEWS.length);
});

test('groupsCsv lists each member of each group it can see', () => {
  const groups = [{ id: 'a', name: 'Staff' }, { id: 'b', name: 'Owners', site: { name: 'Eng' } }, { id: 'c', name: 'Hidden' }];
  const members = { a: [{ name: 'Ann', email: 'ann@x.org' }], b: [{ name: '=Bob', email: 'bob@x.org' }] };
  const text = groupsCsv(groups, (g) => members[g.id]);
  assert.equal(text, '"Group","Belongs to","Name","Email"\r\n"Staff","Organisation","Ann","ann@x.org"\r\n"Owners","Site: Eng","\'=Bob","bob@x.org"\r\n');
});