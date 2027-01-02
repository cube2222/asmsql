//! PostgreSQL as a [kind of source](SourceKind) of the engine: `ATTACH 'postgres://...' AS shop`.

use crate::{Environment, Error, Memory, Query, RemoteTable, Server, Settings, catalog::{self, LISTED, Name}, scan::{BEGIN, CONNECTIONS, Snapshot}};
use extension::{Asked, BoxFuture, GivenOption, Listed, Result, Setting, Source, SourceKind, SourceNames, Table, WrongOption, Zone};
use std::sync::Arc;
use tokio::runtime::Handle;

/// How many connections somebody can ask for. PostgreSQL itself allows 100 for everybody, unless it's told otherwise.
const MOST_CONNECTIONS: i64 = 64;

#[derive(Default)]
pub struct Postgres {
    /// Where to write down how servers let us in, if at all.
    pub memory: Option<Memory>,
}

impl From<Error> for extension::Error {
    fn from(error: Error) -> Self {
        extension::Error::Unreadable(error.to_string())
    }
}

/// How many connections there are at most.
fn connections(option: &GivenOption) -> Option<usize> {
    if let Setting::Number(number @ 1..=MOST_CONNECTIONS) = option.setting { Some(number as usize) } else { None }
}

fn option<'a>(options: &'a [GivenOption], name: &str) -> Option<&'a GivenOption> {
    options.iter().find(|option| option.name == name)
}

impl SourceKind for Postgres {
    fn names(&self) -> &'static SourceNames {
        &SourceNames { schemes: &["postgres", "postgresql"], options: &[("connections", &[]), ("remember", &[])], query: Some("postgres_query") }
    }

    fn check(&self, options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        for (number, option) in options.iter().enumerate() {
            match option.name {
                "remember" if option.setting.as_bool().is_none() => return Err(WrongOption { number, why: "It has to be true or false".into() }),
                "connections" if connections(option).is_none() => return Err(WrongOption { number, why: format!("It has to be a number from 1 to {MOST_CONNECTIONS}") }),
                _ => {}
            }
        }
        Ok(())
    }

    fn attach(&self, url: &str, options: &[GivenOption]) -> Result<Arc<dyn Source>> {
        let remembers = option(options, "remember").and_then(|option| option.setting.as_bool()).unwrap_or(true);
        let server = Server::new(Settings::new(url, "asmsql", &Environment::of_process())?)?.with_memory(self.memory.clone().filter(|_| remembers));
        Ok(Arc::new(Database { server: Arc::new(server), connections: option(options, "connections").and_then(connections).unwrap_or(CONNECTIONS) }))
    }
}

/// A database that was attached.
struct Database {
    server: Arc<Server>,
    connections: usize,
}

/// `shop.orders`, or `shop.public.orders`.
fn name(parts: Vec<String>) -> Result<Name> {
    match <[String; 1]>::try_from(parts) {
        Ok([table]) => Ok(Name { schema: None, table }),
        Err(parts) => match <[String; 2]>::try_from(parts) {
            Ok([schema, table]) => Ok(Name { schema: Some(schema), table }),
            Err(parts) if parts.is_empty() => Err(Error::Table("that's a database in PostgreSQL, and not a table. A table is `<database>.<schema>.<table>`".into()).into()),
            Err(parts) => Err(Error::Table(format!("`{}` isn't a table in PostgreSQL. After the name of the database, there's a schema and a table", parts.join("."))).into()),
        },
    }
}

impl Source for Database {
    fn open(self: Arc<Self>, asked: Vec<Asked>, zone: Zone) -> BoxFuture<Result<Vec<Arc<dyn Table>>>> {
        Box::pin(async move {
            let names = asked.iter().filter_map(|asked| if let Asked::Table(parts) = asked { Some(name(parts.clone())) } else { None }).collect::<Result<Vec<Name>>>()?;
            let (snapshot, relations) = Snapshot::open(self.server.clone(), &names, self.connections).await?;
            let mut relations = relations.into_iter();
            let mut tables = vec![];
            for asked in &asked {
                tables.push(match asked {
                    Asked::Table(_) => RemoteTable::new(snapshot.clone(), relations.next().expect("there's one for each name"), zone),
                    Asked::Query(text) => RemoteTable::of_query(&snapshot, text, zone).await.map_err(|error| extension::Error::Unreadable(format!("postgres_query: {error}")))?,
                });
            }
            RemoteTable::estimate(&snapshot, &mut tables).await;
            Ok(tables.into_iter().map(|table| Arc::new(table) as _).collect())
        })
    }

    fn tables(self: Arc<Self>) -> BoxFuture<Result<Vec<Listed>>> {
        Box::pin(async move {
            let (connection, answers) = self.server.ask(&[BEGIN, LISTED].map(|sql| Query::new(sql).as_text())).await?;
            self.server.take_back(connection, &Handle::current());
            let answers = answers?;
            let [_, listed] = &answers[..] else { return Err(Error::Broken("some answers are missing".into()).into()) };
            Ok(catalog::listed(listed)?)
        })
    }

    fn finish(self: Arc<Self>) -> BoxFuture<()> {
        Box::pin(async move { self.server.finish().await })
    }
}
