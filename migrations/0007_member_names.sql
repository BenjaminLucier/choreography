-- The name a member had when it signed out (`leave` on `choreography mcp`), so what it said still
-- says who said it. Null when the operator removed the member.
alter table "retired_member_id" add column "name" text
    check ("name" is null or length("name") between 1 and 64);

-- The names messages are shown with: every member's, and those of members that signed out. An id
-- is in at most one of the two tables.
create view "member_name" ("id", "name") as
    select "id", "name" from "member"
    union all
    select "id", "name" from "retired_member_id" where "name" is not null;
