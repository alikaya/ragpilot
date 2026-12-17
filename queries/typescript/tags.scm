; TypeScript: the grammar's bundled tags.scm is signature/.d.ts-oriented and
; misses ordinary class/function/method declarations, so ragpilot ships its own
; query in the standard @definition.* / @reference.call convention.
(function_declaration name: (identifier) @name) @definition.function
(class_declaration name: (type_identifier) @name) @definition.class
(abstract_class_declaration name: (type_identifier) @name) @definition.class
(method_definition name: (property_identifier) @name) @definition.method
(interface_declaration name: (type_identifier) @name) @definition.interface
(type_alias_declaration name: (type_identifier) @name) @definition.type
(enum_declaration name: (identifier) @name) @definition.enum
(variable_declarator name: (identifier) @name value: (arrow_function)) @definition.function
(call_expression function: (identifier) @name) @reference.call
(call_expression function: (member_expression property: (property_identifier) @name)) @reference.call
(generator_function_declaration name: (identifier) @name) @definition.function
(variable_declarator name: (identifier) @name value: (function_expression)) @definition.function
(method_definition name: (private_property_identifier) @name) @definition.method
(public_field_definition name: (property_identifier) @name value: (arrow_function)) @definition.method
(call_expression function: (member_expression property: (private_property_identifier) @name)) @reference.call
(new_expression constructor: (identifier) @name) @reference.call
(new_expression constructor: (member_expression property: (property_identifier) @name)) @reference.call
; `await f<T>(x)` parses with the `await` inside the callee.
(call_expression function: (await_expression (identifier) @name)) @reference.call
(call_expression function: (await_expression (member_expression property: (property_identifier) @name))) @reference.call
