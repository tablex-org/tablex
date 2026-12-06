//! Read-only view of the schema metadata that is *already cached*. The
//! completion core never loads anything: an implementation answers from
//! memory or reports "not loaded".

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Relation<'a> {
    /// Schema / database of the relation; `None` when it has no namespace
    /// (treated as the default one).
    pub namespace: Option<&'a str>,
    pub name: &'a str,
    pub view: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Column<'a> {
    pub name: &'a str,
    pub data_type: Option<&'a str>,
}

/// A foreign key, as the catalog caches it: `table` declares it, `referenced`
/// is the table it points to. Names are unqualified.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ForeignKey<'a> {
    pub name: &'a str,
    pub table: &'a str,
    pub columns: &'a [String],
    pub referenced: &'a str,
    pub referenced_columns: &'a [String],
}

pub trait Catalog {
    /// Tables and views visible to the editor.
    fn relations<'a>(&'a self, visit: &mut dyn FnMut(Relation<'a>));

    /// A completion that lists the tables and views of `namespace` (`None`: the default one) or
    /// resolves a table name in it. A catalog that loads lazily notes that those lists are wanted.
    fn expect_relations(&self, _namespace: Option<&str>) {}

    /// Whether the table and view list of `namespace` (`None`: the default one) is fully cached, so a name
    /// that is not in `relations` really is not there. The default: not known.
    fn relations_loaded(&self, _namespace: Option<&str>) -> bool {
        false
    }

    /// Schemas / databases (the default one included).
    fn namespaces<'a>(&'a self, visit: &mut dyn FnMut(&'a str));

    /// Namespace that unqualified names resolve to.
    fn default_namespace(&self) -> Option<&str> {
        None
    }

    /// Columns of a relation. Returns `false` when they are not cached.
    fn columns<'a>(
        &'a self,
        namespace: Option<&str>,
        relation: &str,
        visit: &mut dyn FnMut(Column<'a>),
    ) -> bool;

    /// Foreign keys a relation declares and the ones other tables declare
    /// against it. Returns `false` when they are not cached (the default: a
    /// catalog without foreign key metadata).
    fn foreign_keys<'a>(
        &'a self,
        _namespace: Option<&str>,
        _relation: &str,
        _visit: &mut dyn FnMut(ForeignKey<'a>),
    ) -> bool {
        false
    }

    /// Mongo collection names of the editor's database.
    fn collections<'a>(&'a self, visit: &mut dyn FnMut(&'a str));

    /// Field names observed in the editor's collection (current result columns).
    fn fields<'a>(&'a self, visit: &mut dyn FnMut(&'a str));
}

/// A catalog with nothing cached.
#[cfg(test)]
pub struct EmptyCatalog;

#[cfg(test)]
impl Catalog for EmptyCatalog {
    fn relations<'a>(&'a self, _: &mut dyn FnMut(Relation<'a>)) {}
    fn namespaces<'a>(&'a self, _: &mut dyn FnMut(&'a str)) {}
    fn columns<'a>(&'a self, _: Option<&str>, _: &str, _: &mut dyn FnMut(Column<'a>)) -> bool {
        false
    }
    fn collections<'a>(&'a self, _: &mut dyn FnMut(&'a str)) {}
    fn fields<'a>(&'a self, _: &mut dyn FnMut(&'a str)) {}
}

/// `(namespace, table, [(column, type)])`.
#[cfg(test)]
pub type TableColumns = (Option<String>, String, Vec<(String, Option<String>)>);

/// In-memory catalog for tests and benchmarks.
#[cfg(test)]
#[derive(Default)]
pub struct StaticCatalog {
    pub relations: Vec<(Option<String>, String, bool)>,
    pub namespaces: Vec<String>,
    pub columns: Vec<TableColumns>,
    pub collections: Vec<String>,
    pub fields: Vec<String>,
    pub default_namespace: Option<String>,
    /// The namespaces whose relation lists count as fully loaded (`""`: the default one).
    pub loaded: Vec<String>,
    /// `(name, table, columns, referenced table, referenced columns)`; once
    /// one is added every table counts as loaded.
    pub foreign_keys: Vec<StaticForeignKey>,
}

#[cfg(test)]
pub type StaticForeignKey = (String, String, Vec<String>, String, Vec<String>);

#[cfg(test)]
impl StaticCatalog {
    pub fn table(mut self, name: &str, columns: &[&str]) -> Self {
        self.relations.push((None, name.to_owned(), false));
        self.columns.push((
            None,
            name.to_owned(),
            columns
                .iter()
                .map(|column| ((*column).to_owned(), None))
                .collect(),
        ));
        self
    }

    pub fn typed_table(mut self, name: &str, columns: &[(&str, &str)]) -> Self {
        self.relations.push((None, name.to_owned(), false));
        self.columns.push((
            None,
            name.to_owned(),
            columns
                .iter()
                .map(|(column, ty)| ((*column).to_owned(), Some((*ty).to_owned())))
                .collect(),
        ));
        self
    }

    pub fn view(mut self, name: &str) -> Self {
        self.relations.push((None, name.to_owned(), true));
        self
    }

    pub fn in_schema(mut self, schema: &str, table: &str, columns: &[&str]) -> Self {
        if !self.namespaces.iter().any(|known| known == schema) {
            self.namespaces.push(schema.to_owned());
        }
        self.relations
            .push((Some(schema.to_owned()), table.to_owned(), false));
        self.columns.push((
            Some(schema.to_owned()),
            table.to_owned(),
            columns
                .iter()
                .map(|column| ((*column).to_owned(), None))
                .collect(),
        ));
        self
    }

    /// A foreign key `table(columns)` -> `referenced(referenced_columns)`.
    pub fn foreign_key(
        mut self,
        name: &str,
        table: &str,
        columns: &[&str],
        referenced: &str,
        referenced_columns: &[&str],
    ) -> Self {
        let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        self.foreign_keys.push((
            name.to_owned(),
            table.to_owned(),
            owned(columns),
            referenced.to_owned(),
            owned(referenced_columns),
        ));
        self
    }

    pub fn collections(mut self, names: &[&str]) -> Self {
        self.collections = names.iter().map(|name| (*name).to_owned()).collect();
        self
    }

    pub fn fields(mut self, names: &[&str]) -> Self {
        self.fields = names.iter().map(|name| (*name).to_owned()).collect();
        self
    }
}

#[cfg(test)]
impl Catalog for StaticCatalog {
    fn default_namespace(&self) -> Option<&str> {
        self.default_namespace.as_deref()
    }

    fn relations_loaded(&self, namespace: Option<&str>) -> bool {
        let wanted = namespace.or(self.default_namespace.as_deref()).unwrap_or("");
        self.loaded.iter().any(|loaded| loaded.eq_ignore_ascii_case(wanted))
    }

    fn relations<'a>(&'a self, visit: &mut dyn FnMut(Relation<'a>)) {
        for (namespace, name, view) in &self.relations {
            visit(Relation {
                namespace: namespace.as_deref(),
                name,
                view: *view,
            });
        }
    }

    fn namespaces<'a>(&'a self, visit: &mut dyn FnMut(&'a str)) {
        self.namespaces
            .iter()
            .for_each(|namespace| visit(namespace));
    }

    fn columns<'a>(
        &'a self,
        namespace: Option<&str>,
        relation: &str,
        visit: &mut dyn FnMut(Column<'a>),
    ) -> bool {
        let found = self.columns.iter().find(|(ns, name, _)| {
            ns.as_deref() == namespace && name.eq_ignore_ascii_case(relation)
        });
        let Some((_, _, columns)) = found else {
            return false;
        };
        for (name, data_type) in columns {
            visit(Column {
                name,
                data_type: data_type.as_deref(),
            });
        }
        true
    }

    fn foreign_keys<'a>(
        &'a self,
        _namespace: Option<&str>,
        relation: &str,
        visit: &mut dyn FnMut(ForeignKey<'a>),
    ) -> bool {
        for (name, table, columns, referenced, referenced_columns) in &self.foreign_keys {
            if table.eq_ignore_ascii_case(relation) || referenced.eq_ignore_ascii_case(relation) {
                visit(ForeignKey { name, table, columns, referenced, referenced_columns });
            }
        }
        !self.foreign_keys.is_empty()
    }

    fn collections<'a>(&'a self, visit: &mut dyn FnMut(&'a str)) {
        self.collections.iter().for_each(|name| visit(name));
    }

    fn fields<'a>(&'a self, visit: &mut dyn FnMut(&'a str)) {
        self.fields.iter().for_each(|name| visit(name));
    }
}
