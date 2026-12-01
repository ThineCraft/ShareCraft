-- Every SharePoint library is listed again from the start, once. Until now an item whose
-- permissions changed was read again by itself, and SharePoint marks every item read that way as
-- shared, so it was kept as having permissions of its own and stayed hidden after inheritance was
-- restored. The full listing (the change feed with hierarchical sharing) says which items truly
-- have them. Done as a resync is when Graph asks for one: the bookmark goes, the generation moves
-- on, and items missing from the new listing leave at its end.

update source_graph
   set delta_link = null,
       cursor = null,
       resyncing = true,
       generation = generation + 1;
