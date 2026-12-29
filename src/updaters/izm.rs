use std::{collections::HashSet, str::FromStr};

use chrono::NaiveTime;
use icu::locale::langid;
use icu_casemap::TitlecaseMapper;
use reqwest::header::HeaderMap;
use sqlx::{PgPool, QueryBuilder};
use tracing::{info, warn};

use crate::{
    constants::SLEEP_DURATION,
    models::{
        database::{DatabaseLine, DatabaseLineStop, DatabaseRoute, DatabaseTimetable},
        izm::{
            Direction, EshotLineResponse, EshotLineStation, IzmLinesResponse, IzmLoginBody,
            IzmLoginBodyResponse, IzmSearchResponse, IzmSearchResult,
        },
        token::Token,
        updater::Updater,
    },
    request_client::RequestClient,
};

#[derive(Debug)]
pub struct IzmUpdater {
    pub headers: HeaderMap,
}

impl IzmUpdater {
    pub fn new() -> Self {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.append(
            "Content-Type",
            "application/json; charset=UTF-8".parse().unwrap(),
        );

        Self { headers }
    }
}

impl Updater for IzmUpdater {
    type Item = Self;

    async fn authorize(&self) -> Result<crate::models::token::Token, anyhow::Error> {
        let client = reqwest::Client::new();

        let login_body = IzmLoginBody {
            user_name: "tur".to_string(),
            password: "t@r!".to_string(),
        };

        info!("getting login tokens");
        let login_response = client
            .post("https://appapi.eshot.gov.tr/api/Transportation/Login")
            .headers(self.headers.clone())
            .json(&login_body)
            .send()
            .await?
            .json::<IzmLoginBodyResponse>()
            .await?;

        info!("got login token {}", login_response.data.token);
        info!("getting anonymous user using login token");

        let anonymous_response = client
            .get("https://appapi.eshot.gov.tr/api/TransportationUser/getAnonymousUser")
            .header(
                "authorization",
                format!("bearer {}", login_response.data.token),
            )
            .header("Content-Type", "application/json")
            .header("Accept-Encoding", "gzip")
            .send()
            .await?
            .json::<IzmLoginBodyResponse>()
            .await?;

        Ok(Token {
            access_token: anonymous_response.data.token,
        })
    }

    async fn insert_lines(
        &self,
        db: &PgPool,
        rq: &RequestClient<Self>,
    ) -> Result<(), anyhow::Error> {
        info!("getting lines");

        let lines = rq
            .request(|http, _| {
                http.get("https://acikveriwapi.izmir.bel.tr/AcikVeriEshot/Hatlar/HatlariGetir")
            })
            .await?
            .json::<IzmLinesResponse>()
            .await?
            .data;

        let mapper = TitlecaseMapper::new();

        let lines_insert_result = QueryBuilder::new("INSERT INTO lines (code, name, city)")
            .push_values(&lines, |mut b, record| {
                b.push_bind(&record.line_code);
                b.push_bind(String::from(mapper.titlecase_segment_to_string(
                    &record.line_name,
                    &langid!("tr-TR"),
                    Default::default(),
                )));
                b.push_bind("izmir");
            })
            .push(
                "ON CONFLICT (code, city) DO UPDATE SET
                    name = EXCLUDED.name
            ",
            )
            .build()
            .execute(db)
            .await?;

        info!(
            "inserted/updated {:?} rows",
            lines_insert_result.rows_affected()
        );
        info!("also creating default routes for every line");

        let route_codes = lines
            .iter()
            .flat_map(|line| {
                [
                    DatabaseRoute {
                        agency_id: Some(1),
                        code: Some(line.line_code.to_string()),
                        name: Some(format!("{} - {}", line.line_start, line.line_end)),
                        r#type: Some(3),
                        route_code: Some(format!("{}_G_D0", line.line_code)),
                        description: None,
                        city: "izmir".to_string(),
                    },
                    DatabaseRoute {
                        agency_id: Some(1),
                        code: Some(line.line_code.to_string()),
                        name: Some(format!("{} - {}", line.line_end, line.line_start)),
                        r#type: Some(3),
                        route_code: Some(format!("{}_D_D0", line.line_code)),
                        description: None,
                        city: "izmir".to_string(),
                    },
                ]
            })
            .collect::<Vec<DatabaseRoute>>();

        let routes_insert_result = QueryBuilder::new(
            "INSERT INTO routes (agency_id, code, name, type, description, route_code, city)",
        )
        .push_values(route_codes, |mut b, record| {
            b.push_bind(record.agency_id);
            b.push_bind(record.code);
            b.push_bind(record.name);
            b.push_bind(record.r#type);
            b.push_bind(record.description);
            b.push_bind(record.route_code);
            b.push_bind("izmir");
        })
        .push(
            "
                ON CONFLICT (route_code, city) DO UPDATE SET
                    agency_id=EXCLUDED.agency_id,
                    code=EXCLUDED.code,
                    name=EXCLUDED.name,
                    type=EXCLUDED.type,
                    description=EXCLUDED.description,
                    route_code=EXCLUDED.route_code
            ",
        )
        .build()
        .execute(db)
        .await?;

        info!(
            "inserted/updated {} route rows",
            routes_insert_result.rows_affected()
        );

        Ok(())
    }

    async fn insert_routes(
        &self,
        _db: &PgPool,
        _rq: &RequestClient<Self>,
        _offset: usize,
    ) -> Result<(), anyhow::Error> {
        info!("routes are inserted for izmir when lines are inserted");
        Ok(())
    }

    async fn insert_line_stops(
        &self,
        db: &PgPool,
        rq: &RequestClient<Self>,
        offset: usize,
    ) -> Result<(), anyhow::Error> {
        info!("getting lines");

        let lines = sqlx::query_as!(
            DatabaseLine,
            "SELECT * FROM lines WHERE city = 'izmir' ORDER BY code"
        )
        .fetch_all(db)
        .await?;

        let mut search_cache: HashSet<IzmSearchResult> = HashSet::new();

        for (index, line) in lines.iter().skip(offset).enumerate() {
            let found_in_cache = search_cache.iter().find(|res| res.code == line.code);

            let search_result = match found_in_cache {
                Some(result) => Some(result.clone()),
                None => {
                    let search_results = rq
                        .request(|http, _| {
                            http.post(
                                "https://appapi.eshot.gov.tr/api/Assistant/getLineOrStationByName",
                            )
                            .headers(self.headers.clone())
                            .json(&line.code.to_string())
                        })
                        .await?
                        .json::<IzmSearchResponse>()
                        .await?;

                    search_results.data.clone().into_iter().for_each(|res| {
                        search_cache.insert(res);
                    });

                    search_results
                        .data
                        .into_iter()
                        .find(|res| *res.code == line.code)
                }
            };

            let Some(result) = search_result else {
                warn!(
                    "can't find {} in the cache or search results. Skipping and sleeping for 5 seconds",
                    line.code
                );

                tokio::time::sleep(SLEEP_DURATION).await;
                continue;
            };

            info!(
                "{} getting line id: {}, code: {}",
                index, &result.id, result.code
            );
            let line_data = rq
                .request(|http, _| {
                    http.post("https://appapi.eshot.gov.tr/api/Assistant/getLine")
                        .headers(self.headers.clone())
                        .body(result.id.to_string())
                })
                .await?
                .json::<EshotLineResponse>()
                .await?;

            let mapper = TitlecaseMapper::new();

            for route in line_data.data {
                let route_code = format!(
                    "{}_{:?}_D0",
                    line.code,
                    Direction::try_from(route.direction).unwrap()
                );

                info!("inserting stops for {}", route_code);

                let mut stop_codes: HashSet<i32> = HashSet::new();
                let stops: Vec<&EshotLineStation> = route
                    .stations
                    .iter()
                    .filter_map(|x| {
                        if stop_codes.contains(&x.id) {
                            None
                        } else {
                            stop_codes.insert(x.id);
                            Some(x)
                        }
                    })
                    .collect();

                let insert_stops_result = QueryBuilder::new(
                    "INSERT INTO stops (stop_code, name, lng, lat, location, city)",
                )
                .push_values(&stops, |mut b, record| {
                    let location = geo_types::Geometry::Point(geo_types::Point(geo_types::Coord {
                        x: record.lng,
                        y: record.lat,
                    }));

                    b.push_bind(record.id)
                        .push_bind(String::from(mapper.titlecase_segment_to_string(
                            &record.name,
                            &langid!("tr-TR"),
                            Default::default(),
                        )))
                        .push_bind(record.lng)
                        .push_bind(record.lat)
                        .push_bind(geozero::wkb::Encode(location))
                        .push_bind("izmir");
                })
                .push(
                    "ON CONFLICT (stop_code, city) DO UPDATE SET
                            name=EXCLUDED.name,
                            lng=EXCLUDED.lng,
                            lat=EXCLUDED.lat,
                            location=EXCLUDED.location",
                )
                .build()
                .execute(db)
                .await?;

                info!(
                    "inserted {} stops for {}",
                    insert_stops_result.rows_affected(),
                    route_code
                );

                let mut found_line_stops: HashSet<String> = HashSet::new();
                let stations_with_order =
                    route
                        .stations
                        .iter()
                        .enumerate()
                        .filter_map(|(index, station)| {
                            let target = format!("{}-{}", route_code, station.code);

                            if found_line_stops.contains(&target) {
                                None
                            } else {
                                found_line_stops.insert(target);
                                Some(DatabaseLineStop {
                                    city: "izmir".to_string(),
                                    line_code: line.code.to_string(),
                                    stop_code: station.id,
                                    route_code: route_code.to_string(),
                                    stop_order: index as i32 + 1,
                                })
                            }
                        });

                info!("inserting line_stops for {}", route_code);
                let insert_line_stops_result = QueryBuilder::new(
                    "INSERT INTO line_stops (line_code, stop_code, route_code, stop_order, city)",
                )
                .push_values(stations_with_order, |mut b, station| {
                    b.push_bind(&line.code)
                        .push_bind(station.stop_code)
                        .push_bind(&route_code)
                        .push_bind(station.stop_order)
                        .push_bind("izmir");
                })
                .push(
                    "ON CONFLICT (route_code, stop_code, city)
                    DO UPDATE SET
                        stop_order=EXCLUDED.stop_order
                        ",
                )
                .build()
                .execute(db)
                .await?;

                info!(
                    "inserted {} line stops for {}",
                    insert_line_stops_result.rows_affected(),
                    &route_code
                );

                let mut latlngs: Vec<geo_types::Coord<f64>> = Vec::new();

                for line in route.tracks {
                    let pairs = line.split_whitespace();
                    for pair in pairs {
                        let mut coords = pair.split(",");
                        if let (Some(y), Some(x)) = (coords.next(), coords.next()) {
                            let x_parsed = x.parse::<f64>().unwrap();
                            let y_parsed = y.parse::<f64>().unwrap();

                            latlngs.push(geo_types::Coord {
                                x: x_parsed,
                                y: y_parsed,
                            });
                        }
                    }
                }

                let line = geo_types::LineString::new(latlngs);
                let geo = geo_types::Geometry::LineString(line);

                let insert_route_paths = sqlx::query!(
                    r#"
                        INSERT INTO
                            route_paths (route_code, path, city)
                        VALUES
                            ($1, $2, $3)
                        ON CONFLICT (route_code, city) DO UPDATE SET
                            path=EXCLUDED.path
                    "#,
                    &route_code,
                    geozero::wkb::Encode(geo) as _,
                    "izmir"
                )
                .execute(db)
                .await?;

                info!(
                    "inserted {} route paths for {}",
                    insert_route_paths.rows_affected(),
                    &route_code
                );

                info!("inserting timetable");
                let sunday = 0b1000000;
                let monday = 0b0000001;
                let tuesday = 0b0000010;
                let wednesday = 0b0000100;
                let thursday = 0b0001000;
                let friday = 0b0010000;
                let saturday = 0b0100000;

                let mut timetable = DatabaseTimetable {
                    city: "izmir".to_string(),
                    route_code,
                    ..Default::default()
                };

                for table in route.times {
                    let Ok(to_insert) = NaiveTime::from_str(&table.time) else {
                        continue;
                    };

                    if (table.day & monday) != 0 {
                        timetable.monday.push(to_insert);
                    }
                    if (table.day & tuesday) != 0 {
                        timetable.tuesday.push(to_insert);
                    }
                    if (table.day & wednesday) != 0 {
                        timetable.wednesday.push(to_insert);
                    }
                    if (table.day & thursday) != 0 {
                        timetable.thursday.push(to_insert);
                    }
                    if (table.day & friday) != 0 {
                        timetable.friday.push(to_insert);
                    }
                    if (table.day & sunday) != 0 {
                        timetable.sunday.push(to_insert);
                    }
                    if (table.day & saturday) != 0 {
                        timetable.saturday.push(to_insert);
                    }
                }

                let inserted_timetable = sqlx::query!("
                    INSERT INTO timetable (route_code, city, sunday, monday, tuesday, wednesday, thursday, friday, saturday)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (route_code, city) DO UPDATE SET
                        sunday=EXCLUDED.sunday,
                        monday=EXCLUDED.monday,
                        tuesday=EXCLUDED.tuesday,
                        wednesday=EXCLUDED.wednesday,
                        thursday=EXCLUDED.thursday,
                        friday=EXCLUDED.friday,
                        saturday=EXCLUDED.saturday
                    ",
                    timetable.route_code,
                    timetable.city,
                    &timetable.sunday,
                    &timetable.monday,
                    &timetable.tuesday,
                    &timetable.wednesday,
                    &timetable.thursday,
                    &timetable.friday,
                    &timetable.saturday
                )
                    .execute(db)
                    .await?;

                info!(
                    "inserted {} timetable row",
                    inserted_timetable.rows_affected()
                );
            }

            info!("sleeping for {} seconds", SLEEP_DURATION.as_secs());
            tokio::time::sleep(SLEEP_DURATION).await;
        }

        Ok(())
    }

    async fn insert_route_paths(
        &self,
        _db: &PgPool,
        _rq: &RequestClient<Self>,
        _offset: usize,
    ) -> Result<(), anyhow::Error> {
        info!("route paths for izmir inserted when line stops are inserted");
        Ok(())
    }

    async fn insert_timetable(
        &self,
        _db: &PgPool,
        _rq: &RequestClient<Self>,
        _offset: usize,
    ) -> Result<(), anyhow::Error> {
        info!("timetable for izmir inserted when line stops are inserted");
        Ok(())
    }
}
