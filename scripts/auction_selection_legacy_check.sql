-- 仅复核旧推送。不是完整竞价批次，历史日线可能已修订。不得写入前瞻名单。
PRAGMA query_only=ON;
WITH days AS (
  SELECT date, lead(date) OVER (ORDER BY date) d1, lead(date,5) OVER (ORDER BY date) d5
  FROM stock_daily WHERE date BETWEEN '2026-11-19' AND '2026-12-18' AND volume>0
  GROUP BY date
), raw AS (
  SELECT date(push_time) d, code, push_price, json_extract(metric_json,'$.vol_ratio') r,
    json_extract(metric_json,'$.price_chg_pct') gap,
    row_number() OVER (PARTITION BY date(push_time),code ORDER BY push_time,id) first_row
  FROM pushed_stocks WHERE push_kind='P-02' AND date(push_time) BETWEEN '2026-11-19' AND '2026-12-21'
    AND time(push_time)>='09:25:00' AND time(push_time)<'09:30:00'
), ranked AS (
  SELECT *, row_number() OVER (PARTITION BY d ORDER BY r DESC, code) rk FROM raw
  WHERE first_row=1 AND r>0 AND push_price>0 AND gap IS NOT NULL
), history AS (
  SELECT s.d,s.code,h.close,h.date,h.updated_at,
         row_number() OVER (PARTITION BY s.d,s.code ORDER BY h.date DESC) seq
  FROM ranked s JOIN stock_daily h ON h.rowid IN (
      SELECT t.rowid FROM stock_daily t WHERE t.code=s.code AND t.date<s.d
        AND t.is_suspended=0 AND t.volume>0 AND t.close>0 ORDER BY date DESC LIMIT 60
    )
  WHERE s.r>=5
), trends AS (
  SELECT d, code, avg(close) ma60,avg(close) FILTER (WHERE seq<=20) ma20,
         max(updated_at>=d) revised
  FROM history GROUP BY d,code HAVING count(*)=60 AND max(date)=(
    SELECT max(date) FROM stock_daily t WHERE t.date<history.d AND t.volume>0
  )
), vals AS (
  SELECT s.d,r,rk,tr.revised,(push_price<tr.ma60 AND tr.ma20<tr.ma60) weak,
         100.0*(b.close/a.open-1) ret1,100.0*(c.close/a.open-1) ret5
  FROM ranked s LEFT JOIN days ON s.d=days.date
  LEFT JOIN stock_daily a ON a.code=s.code AND a.date=s.d AND a.is_suspended=0 AND a.volume>0 AND a.open>0
  LEFT JOIN stock_daily b ON b.code=s.code AND b.date=days.d1 AND b.is_suspended=0 AND b.volume>0 AND b.close>0
  LEFT JOIN stock_daily c ON c.code=s.code AND c.date=days.d5 AND c.is_suspended=0 AND c.volume>0 AND c.close>0
  LEFT JOIN trends tr ON tr.d=s.d AND tr.code=s.code
), groups AS (
  SELECT CASE WHEN r<5 THEN 'below' WHEN rk<=2 THEN 'top2' ELSE 'rest' END grp,* FROM vals
  UNION ALL SELECT 'qualified',* FROM vals WHERE r>=5
  UNION ALL SELECT 'trend_top2',* FROM vals WHERE r>=5 AND rk<=2 AND weak=0
  UNION ALL SELECT 'top2_weak',* FROM vals WHERE r>=5 AND rk<=2 AND weak=1
)
SELECT grp,count(*) n,sum(revised) revised,count(ret1) d1_eval,sum(ret1>0) d1_up,round(avg(ret1),4) d1_mean,
       count(ret5) d5_eval,sum(ret5>0) d5_up,round(avg(ret5),4) d5_mean
FROM groups GROUP BY grp;
