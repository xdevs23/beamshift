// SPDX-License-Identifier: AGPL-3.0-only

macro_rules! define_wire_enum {
    (
        pub enum $EnumName:ident {
            $($body:tt)*
        }
        unknown = $unknown_kind:ident;
    ) => {
        define_wire_enum! {
            @variants
            ctx: [ $EnumName, $unknown_kind, serializer, state, map, VariantIndex ],
            acc: [ [], [], [], [], [], [] ],
            rest: [ $($body)* ]
        }
    };

    (
        @variants
        ctx: [ $EnumName:ident, $unknown_kind:ident, $ser:ident, $state:ident, $map:ident, $idx:ident ],
        acc: [
            [ $($enum_variants:tt)* ],
            [ $($indices:ident,)* ],
            [ $($ser_arms:tt)* ],
            [ $($unit_arms:tt)* ],
            [ $($non_unit_names:ident,)* ],
            [ $($map_arms:tt)* ]
        ],
        rest: []
    ) => {
        define_wire_enum! {
            @emit_enum
            enum_name: $EnumName,
            unknown_kind: $unknown_kind,
            enum_variants: [ $($enum_variants)* ]
        }

        impl serde::Serialize for $EnumName {
            fn serialize<S: serde::Serializer>(&self, $ser: S) -> Result<S::Ok, S::Error> {
                #[repr(u32)]
                enum $idx {
                    $($indices,)*
                }

                match self {
                    $($ser_arms)*
                    define_wire_enum!(@unknown_pat $unknown_kind) => {
                        Err(serde::ser::Error::custom(
                            crate::protocol::wire_compat::UNKNOWN_WIRE_VARIANT_SERIALIZE_ERROR,
                        ))
                    }
                }
            }
        }

        impl<'de> serde::Deserialize<'de> for $EnumName {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                fn decode_unit_variant<E: serde::de::Error>(
                    name: &str,
                ) -> Result<Option<$EnumName>, E> {
                    const NON_UNIT: &[&str] = &[ $( stringify!($non_unit_names), )* ];
                    if NON_UNIT.contains(&name) {
                        return Err(serde::de::Error::invalid_type(
                            serde::de::Unexpected::Str(name),
                            &"externally tagged variant map",
                        ));
                    }
                    match name {
                        $($unit_arms)*
                        _ => Ok(None),
                    }
                }

                struct WireEnumVisitor;

                impl<'de> serde::de::Visitor<'de> for WireEnumVisitor {
                    type Value = $EnumName;

                    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        write!(formatter, "an externally tagged {}", stringify!($EnumName))
                    }

                    fn visit_str<E: serde::de::Error>(
                        self,
                        value: &str,
                    ) -> Result<Self::Value, E> {
                        match decode_unit_variant(value)? {
                            Some(variant) => Ok(variant),
                            None => Ok(define_wire_enum!(
                                @unknown_from_str $unknown_kind,
                                $EnumName,
                                value
                            )),
                        }
                    }

                    fn visit_string<E: serde::de::Error>(
                        self,
                        value: String,
                    ) -> Result<Self::Value, E> {
                        match decode_unit_variant(&value)? {
                            Some(variant) => Ok(variant),
                            None => Ok(define_wire_enum!(
                                @unknown_from_string $unknown_kind,
                                $EnumName,
                                value
                            )),
                        }
                    }

                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        mut $map: A,
                    ) -> Result<Self::Value, A::Error> {
                        let Some(key) =
                            $map.next_key::<crate::protocol::wire_compat::WireKey<'de>>()?
                        else {
                            return Err(serde::de::Error::custom(
                                "expected externally tagged enum object with one key",
                            ));
                        };
                        let decoded = match key.as_str() {
                            $($map_arms)*
                            _ => {
                                let serde::de::IgnoredAny = $map.next_value()?;
                                define_wire_enum!(
                                    @unknown_from_key $unknown_kind,
                                    $EnumName,
                                    key
                                )
                            }
                        };
                        if $map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                            return Err(serde::de::Error::custom(
                                "expected externally tagged enum object with a single key",
                            ));
                        }
                        Ok(decoded)
                    }
                }

                deserializer.deserialize_any(WireEnumVisitor)
            }
        }
    };

    (
        @variants
        ctx: [ $EnumName:ident, $unknown_kind:ident, $ser:ident, $state:ident, $map:ident, $idx:ident ],
        acc: [
            [ $($enum_variants:tt)* ],
            [ $($indices:ident,)* ],
            [ $($ser_arms:tt)* ],
            [ $($unit_arms:tt)* ],
            [ $($non_unit_names:ident,)* ],
            [ $($map_arms:tt)* ]
        ],
        rest: [ $Variant:ident ( $ty:ty ) $(, $($rest:tt)* )? ]
    ) => {
        define_wire_enum! {
            @variants
            ctx: [ $EnumName, $unknown_kind, $ser, $state, $map, $idx ],
            acc: [
                [ $($enum_variants)* $Variant($ty), ],
                [ $($indices,)* $Variant, ],
                [
                    $($ser_arms)*
                    Self::$Variant(value) => $ser.serialize_newtype_variant(
                        stringify!($EnumName),
                        $idx::$Variant as u32,
                        stringify!($Variant),
                        value,
                    ),
                ],
                [ $($unit_arms)* ],
                [ $($non_unit_names,)* $Variant, ],
                [
                    $($map_arms)*
                    stringify!($Variant) => $EnumName::$Variant($map.next_value()?),
                ]
            ],
            rest: [ $($($rest)*)? ]
        }
    };

    (
        @variants
        ctx: $ctx:tt,
        acc: $acc:tt,
        rest: [ $Variant:ident { $($fields:tt)* } $(, $($rest:tt)* )? ]
    ) => {
        define_wire_enum! {
            @fields
            ctx: $ctx,
            acc: $acc,
            variant: $Variant,
            fields: [ [], [], [], [], [] ],
            field_rest: [ $($fields)* ],
            variant_rest: [ $($($rest)*)? ]
        }
    };

    (
        @variants
        ctx: [ $EnumName:ident, $unknown_kind:ident, $ser:ident, $state:ident, $map:ident, $idx:ident ],
        acc: [
            [ $($enum_variants:tt)* ],
            [ $($indices:ident,)* ],
            [ $($ser_arms:tt)* ],
            [ $($unit_arms:tt)* ],
            [ $($non_unit_names:ident,)* ],
            [ $($map_arms:tt)* ]
        ],
        rest: [ $Variant:ident $(, $($rest:tt)* )? ]
    ) => {
        define_wire_enum! {
            @variants
            ctx: [ $EnumName, $unknown_kind, $ser, $state, $map, $idx ],
            acc: [
                [ $($enum_variants)* $Variant, ],
                [ $($indices,)* $Variant, ],
                [
                    $($ser_arms)*
                    Self::$Variant => $ser.serialize_unit_variant(
                        stringify!($EnumName),
                        $idx::$Variant as u32,
                        stringify!($Variant),
                    ),
                ],
                [
                    $($unit_arms)*
                    stringify!($Variant) => Ok(Some($EnumName::$Variant)),
                ],
                [ $($non_unit_names,)* ],
                [
                    $($map_arms)*
                    stringify!($Variant) => {
                        let () = $map.next_value()?;
                        $EnumName::$Variant
                    }
                ]
            ],
            rest: [ $($($rest)*)? ]
        }
    };

    (
        @fields
        ctx: [ $EnumName:ident, $unknown_kind:ident, $ser:ident, $state:ident, $map:ident, $idx:ident ],
        acc: [
            [ $($enum_variants:tt)* ],
            [ $($indices:ident,)* ],
            [ $($ser_arms:tt)* ],
            [ $($unit_arms:tt)* ],
            [ $($non_unit_names:ident,)* ],
            [ $($map_arms:tt)* ]
        ],
        variant: $Variant:ident,
        fields: [
            [ $($enum_fields:tt)* ],
            [ $($de_fields:tt)* ],
            [ $($field_names:ident,)* ],
            [ $($ser_counts:expr,)* ],
            [ $($ser_stmts:tt)* ]
        ],
        field_rest: [],
        variant_rest: [ $($variant_rest:tt)* ]
    ) => {
        define_wire_enum! {
            @variants
            ctx: [ $EnumName, $unknown_kind, $ser, $state, $map, $idx ],
            acc: [
                [ $($enum_variants)* $Variant { $($enum_fields)* }, ],
                [ $($indices,)* $Variant, ],
                [
                    $($ser_arms)*
                    Self::$Variant { $($field_names,)* } => {
                        use serde::ser::SerializeStructVariant;
                        let field_count: usize = [ $($ser_counts,)* ].into_iter().sum();
                        let mut $state = $ser.serialize_struct_variant(
                            stringify!($EnumName),
                            $idx::$Variant as u32,
                            stringify!($Variant),
                            field_count,
                        )?;
                        $($ser_stmts)*
                        $state.end()
                    }
                ],
                [ $($unit_arms)* ],
                [ $($non_unit_names,)* $Variant, ],
                [
                    $($map_arms)*
                    stringify!($Variant) => {
                        #[derive(serde::Deserialize)]
                        struct Payload {
                            $($de_fields)*
                        }
                        let payload: Payload = $map.next_value()?;
                        $EnumName::$Variant {
                            $($field_names: payload.$field_names,)*
                        }
                    }
                ]
            ],
            rest: [ $($variant_rest)* ]
        }
    };

    (
        @fields
        ctx: [ $EnumName:ident, $unknown_kind:ident, $ser:ident, $state:ident, $map:ident, $idx:ident ],
        acc: $acc:tt,
        variant: $Variant:ident,
        fields: [
            [ $($enum_fields:tt)* ],
            [ $($de_fields:tt)* ],
            [ $($field_names:ident,)* ],
            [ $($ser_counts:expr,)* ],
            [ $($ser_stmts:tt)* ]
        ],
        field_rest: [
            #[wire(default, skip_if = $skip_fn:path)]
            $fname:ident : $fty:ty $(, $($field_rest:tt)* )?
        ],
        variant_rest: $variant_rest:tt
    ) => {
        define_wire_enum! {
            @fields
            ctx: [ $EnumName, $unknown_kind, $ser, $state, $map, $idx ],
            acc: $acc,
            variant: $Variant,
            fields: [
                [ $($enum_fields)* $fname: $fty, ],
                [ $($de_fields)* #[serde(default)] $fname: $fty, ],
                [ $($field_names,)* $fname, ],
                [ $($ser_counts,)* usize::from(!$skip_fn($fname)), ],
                [
                    $($ser_stmts)*
                    if !$skip_fn($fname) {
                        $state.serialize_field(stringify!($fname), $fname)?;
                    }
                ]
            ],
            field_rest: [ $($($field_rest)*)? ],
            variant_rest: $variant_rest
        }
    };

    (
        @fields
        ctx: [ $EnumName:ident, $unknown_kind:ident, $ser:ident, $state:ident, $map:ident, $idx:ident ],
        acc: $acc:tt,
        variant: $Variant:ident,
        fields: [
            [ $($enum_fields:tt)* ],
            [ $($de_fields:tt)* ],
            [ $($field_names:ident,)* ],
            [ $($ser_counts:expr,)* ],
            [ $($ser_stmts:tt)* ]
        ],
        field_rest: [
            #[wire(default)]
            $fname:ident : $fty:ty $(, $($field_rest:tt)* )?
        ],
        variant_rest: $variant_rest:tt
    ) => {
        define_wire_enum! {
            @fields
            ctx: [ $EnumName, $unknown_kind, $ser, $state, $map, $idx ],
            acc: $acc,
            variant: $Variant,
            fields: [
                [ $($enum_fields)* $fname: $fty, ],
                [ $($de_fields)* #[serde(default)] $fname: $fty, ],
                [ $($field_names,)* $fname, ],
                [ $($ser_counts,)* 1usize, ],
                [
                    $($ser_stmts)*
                    $state.serialize_field(stringify!($fname), $fname)?;
                ]
            ],
            field_rest: [ $($($field_rest)*)? ],
            variant_rest: $variant_rest
        }
    };

    (
        @fields
        ctx: [ $EnumName:ident, $unknown_kind:ident, $ser:ident, $state:ident, $map:ident, $idx:ident ],
        acc: $acc:tt,
        variant: $Variant:ident,
        fields: [
            [ $($enum_fields:tt)* ],
            [ $($de_fields:tt)* ],
            [ $($field_names:ident,)* ],
            [ $($ser_counts:expr,)* ],
            [ $($ser_stmts:tt)* ]
        ],
        field_rest: [
            $fname:ident : $fty:ty $(, $($field_rest:tt)* )?
        ],
        variant_rest: $variant_rest:tt
    ) => {
        define_wire_enum! {
            @fields
            ctx: [ $EnumName, $unknown_kind, $ser, $state, $map, $idx ],
            acc: $acc,
            variant: $Variant,
            fields: [
                [ $($enum_fields)* $fname: $fty, ],
                [ $($de_fields)* $fname: $fty, ],
                [ $($field_names,)* $fname, ],
                [ $($ser_counts,)* 1usize, ],
                [
                    $($ser_stmts)*
                    $state.serialize_field(stringify!($fname), $fname)?;
                ]
            ],
            field_rest: [ $($($field_rest)*)? ],
            variant_rest: $variant_rest
        }
    };

    (@unknown_pat named) => { Self::Unknown { .. } };
    (@unknown_pat unit) => { Self::Unknown };
    (@unknown_from_str named, $EnumName:ident, $value:expr) => {
        $EnumName::Unknown { variant: $value.to_owned() }
    };
    (@unknown_from_str unit, $EnumName:ident, $value:expr) => { $EnumName::Unknown };
    (@unknown_from_string named, $EnumName:ident, $value:expr) => {
        $EnumName::Unknown { variant: $value }
    };
    (@unknown_from_string unit, $EnumName:ident, $value:expr) => { $EnumName::Unknown };
    (@unknown_from_key named, $EnumName:ident, $key:expr) => {
        $EnumName::Unknown { variant: $key.into_owned() }
    };
    (@unknown_from_key unit, $EnumName:ident, $key:expr) => { $EnumName::Unknown };

    (
        @emit_enum
        enum_name: $EnumName:ident,
        unknown_kind: named,
        enum_variants: [ $($enum_variants:tt)* ]
    ) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum $EnumName {
            $($enum_variants)*
            Unknown { variant: String },
        }
    };

    (
        @emit_enum
        enum_name: $EnumName:ident,
        unknown_kind: unit,
        enum_variants: [ $($enum_variants:tt)* ]
    ) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum $EnumName {
            $($enum_variants)*
            Unknown,
        }
    };
}

pub(super) use define_wire_enum;
