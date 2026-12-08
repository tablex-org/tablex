//! The templates Generate Code starts from, one per language. The syntax is in `template`; the names a template can use are listed
//! in `mod.rs` (`context`) and shown in the dialog.

use super::Language;

const RUST: &str = r#"use serde::{Deserialize, Serialize};

{{#comment}}
/// {{comment}}
{{/comment}}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct {{type_name}} {
{{#columns}}
{{#comment}}
    /// {{comment}}
{{/comment}}
{{#renamed}}
    #[serde(rename = "{{column}}")]
{{/renamed}}
    pub {{name}}: {{type}},
{{/columns}}
}
"#;

const GO: &str = r#"package model

{{#imports}}
import "{{name}}"
{{/imports}}
{{#has_imports}}

{{/has_imports}}
{{#comment}}
// {{type_name}} {{comment}}
{{/comment}}
type {{type_name}} struct {
{{#columns}}
{{#comment}}
	// {{comment}}
{{/comment}}
	{{name}} {{type}} `db:"{{column}}" json:"{{column}}"`
{{/columns}}
}
"#;

const TYPESCRIPT: &str = r#"{{#comment}}
/** {{comment}} */
{{/comment}}
export interface {{type_name}} {
{{#columns}}
{{#comment}}
  /** {{comment}} */
{{/comment}}
  {{name}}: {{type}};
{{/columns}}
}
"#;

const PYTHON_DATACLASS: &str = r#"{{#imports}}
{{name}}
{{/imports}}
{{#has_imports}}

{{/has_imports}}

@dataclass
class {{type_name}}:
{{#comment}}
    """{{comment}}"""

{{/comment}}
{{#columns}}
{{#comment}}
    # {{comment}}
{{/comment}}
    {{name}}: {{type}}
{{/columns}}
{{^columns}}
    pass
{{/columns}}
"#;

const PYTHON_PYDANTIC: &str = r#"{{#imports}}
{{name}}
{{/imports}}
{{#has_imports}}

{{/has_imports}}

class {{type_name}}(BaseModel):
{{#comment}}
    """{{comment}}"""

{{/comment}}
{{#columns}}
{{#comment}}
    # {{comment}}
{{/comment}}
    {{name}}: {{type}}{{#nullable}} = None{{/nullable}}
{{/columns}}
{{^columns}}
    pass
{{/columns}}
"#;

const JAVA: &str = r#"{{#imports}}
import {{name}};
{{/imports}}
{{#has_imports}}

{{/has_imports}}
{{#comment}}
/** {{comment}} */
{{/comment}}
public record {{type_name}}(
{{#columns}}
{{#comment}}
    /** {{comment}} */
{{/comment}}
    {{type}} {{name}}{{^last}},{{/last}}
{{/columns}}
) {}
"#;

const CSHARP: &str = r#"{{#imports}}
using {{name}};
{{/imports}}
{{#has_imports}}

{{/has_imports}}
{{#comment}}
/// <summary>{{comment}}</summary>
{{/comment}}
public record {{type_name}}(
{{#columns}}
{{#comment}}
    /// <summary>{{comment}}</summary>
{{/comment}}
    {{type}} {{name}}{{^last}},{{/last}}
{{/columns}}
);
"#;

const KOTLIN: &str = r#"{{#imports}}
import {{name}}
{{/imports}}
{{#has_imports}}

{{/has_imports}}
{{#comment}}
/** {{comment}} */
{{/comment}}
data class {{type_name}}(
{{#columns}}
{{#comment}}
    /** {{comment}} */
{{/comment}}
    val {{name}}: {{type}}{{^last}},{{/last}}
{{/columns}}
)
"#;

/// The template tablex ships for `language`.
pub fn template_for(language: Language) -> &'static str {
    match language {
        Language::Rust => RUST,
        Language::Go => GO,
        Language::TypeScript => TYPESCRIPT,
        Language::PythonDataclass => PYTHON_DATACLASS,
        Language::PythonPydantic => PYTHON_PYDANTIC,
        Language::Java => JAVA,
        Language::CSharp => CSHARP,
        Language::Kotlin => KOTLIN,
    }
}
