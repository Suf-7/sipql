export interface Example {
  title: string;
  note: string;
  sql: string;
}

export const EXAMPLES: Example[] = [
  {
    title: "The first minutes of congestion pricing",
    note: "A few seconds of one night, out of 18 months. The log rules out 17 files, and the page index does the rest.",
    sql: `-- New York started charging for driving into Manhattan
-- at midnight on 5 January 2025. The first taxi trips after that:
select pickup_at, p.zone as pickup, d.zone as dropoff,
       distance_mi, fare, congestion_fee
from trips
join zones p on pickup_zone = p.zone_id
join zones d on dropoff_zone = d.zone_id
where pickup_at between '2025-01-05 00:00:00' and '2025-01-05 00:00:20'
order by pickup_at`,
  },
  {
    title: "Did it make taxis faster?",
    note: "Barely, going by March 2024 against March 2025. Sixteen of eighteen files are never opened.",
    sql: `-- Average speed of trips inside Manhattan on weekdays,
-- the March before the charge and the March after it.
select hour(pickup_at) as hour,
       avg(distance_mi / (duration_s / 3600.0))
         filter (where year(pickup_at) = 2024) as mph_2024,
       avg(distance_mi / (duration_s / 3600.0))
         filter (where year(pickup_at) = 2025) as mph_2025
from trips
join zones p on pickup_zone = p.zone_id
join zones d on dropoff_zone = d.zone_id
where (date_trunc('month', pickup_at) = '2024-03-01'
    or date_trunc('month', pickup_at) = '2025-03-01')
  and p.borough = 'Manhattan' and d.borough = 'Manhattan'
  and dayofweek(pickup_at) between 1 and 5
  and duration_s between 60 and 7200
  and distance_mi between 0.1 and 30
group by 1
order by 1`,
  },
  {
    title: "Count 65 million rows",
    note: "The Delta log already knows. Nothing is downloaded.",
    sql: `select count(*) as trips,
       min(pickup_zone) as lowest_zone,
       max(pickup_zone) as highest_zone
from trips`,
  },
  {
    title: "Busiest hours of the week",
    note: "A true full scan: every row, but one column out of eleven.",
    sql: `select dayname(pickup_at) as day,
       hour(pickup_at) as hour,
       count(*) as trips
from trips
group by 1, 2
order by trips desc
limit 10`,
  },
  {
    title: "Best tips by borough",
    note: "Window functions over an aggregate, on one week of data.",
    sql: `with tips as (
  select borough, zone,
         count(*) as trips,
         100 * sum(tip) / sum(fare) as tip_pct
  from trips
  join zones on pickup_zone = zone_id
  where pickup_at >= '2025-06-01' and pickup_at < '2025-06-08'
    and payment_type = 1 and fare > 0
  group by borough, zone
  having count(*) >= 100
)
select * from (
  select *, rank() over (partition by borough order by tip_pct desc) as place
  from tips
)
where place <= 3
order by borough, place`,
  },
  {
    title: "Lahore smog, files in arrival order",
    note: "Version 0 of the table: rows sorted by time, so Lahore is scattered over every page.",
    sql: `-- Run this, then the next example. Same rows, same answer.
select date_trunc('month', observed_at) as month,
       avg(pm2_5) as pm2_5
from air_quality version as of 0
where city = 'Lahore'
group by 1
order by 1`,
  },
  {
    title: "Lahore smog, files clustered by city",
    note: "Version 1: the same rows sorted by city first. Now most of the file can be skipped.",
    sql: `-- The table was rewritten in version 1, sorted by city.
select date_trunc('month', observed_at) as month,
       avg(pm2_5) as pm2_5
from air_quality version as of 1
where city = 'Lahore'
group by 1
order by 1`,
  },
];

export const RULES: [key: string, label: string, help: string][] = [
  ["file_skipping", "Skip files", "Drop files whose min and max in the Delta log rule out a match"],
  ["row_group_skipping", "Skip row groups", "The same check with the statistics in each Parquet footer"],
  ["page_skipping", "Skip pages", "The same check with the page index, about 20,000 rows at a time"],
  ["late_materialization", "Late materialization", "Read filter columns first, then only the pages of other columns that still have matching rows"],
  ["join_filters", "Join filters", "Send the keys found on the small side of a join to the scan on the large side"],
  ["filter_pushdown", "Filter pushdown", "Move conditions below joins and aggregates into the scan. The skipping rules depend on it"],
  ["limit_pushdown", "Limit pushdown", "Stop reading once LIMIT is satisfied"],
  ["metadata_answers", "Answer from metadata", "Take count, min and max from the Delta log when possible"],
  ["column_pruning", "Column pruning", "Read only the columns the query uses. Turning this off can download a lot"],
];
