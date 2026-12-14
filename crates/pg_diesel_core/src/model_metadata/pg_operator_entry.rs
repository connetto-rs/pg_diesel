//! Stored operator signatures, relations, and planner metadata.

use std::sync::Arc;

use diesel::{PgConnection, QueryDsl, RunQueryDsl, SelectableHelper};
use sql_traits::{
    structs::TargetName,
    traits::{CatalogOrigin, DatabaseLike, Metadata, OperatorKind, OperatorLike},
};

use crate::{PgDieselDatabase, model_metadata::PgFunction, models::PgOperator};

use super::catalog_identity::{CatalogIdentity, CatalogObjects};

/// An operator signature resolved by catalog OIDs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PgOperatorEntry {
    /// The operator's catalog OID.
    oid: u32,
    /// The operator's stored identity.
    target: CatalogIdentity,
    /// The operand positions recorded independently of type availability.
    kind: OperatorKind,
    /// The left operand type, absent for prefix operators.
    left: Option<Arc<CatalogIdentity>>,
    /// The right operand type, when available.
    right: Option<Arc<CatalogIdentity>>,
    /// The result type, absent for shells.
    result: Option<Arc<CatalogIdentity>>,
    /// The exact loaded function referenced by `oprcode`.
    implementation: Option<Arc<PgFunction>>,
    /// The commutator's position in the catalog operator slice.
    commutator: Option<usize>,
    /// The negator's position in the catalog operator slice.
    negator: Option<usize>,
    /// Whether the operator supports hash joins.
    can_hash: bool,
    /// Whether the operator supports merge joins.
    can_merge: bool,
    /// The exact loaded restriction selectivity function.
    restriction_estimator: Option<Arc<PgFunction>>,
    /// The exact loaded join selectivity function.
    join_estimator: Option<Arc<PgFunction>>,
}

impl PgOperatorEntry {
    /// Returns the operator's catalog OID.
    #[must_use]
    pub const fn oid(&self) -> u32 {
        self.oid
    }

    /// Loads operator signatures and relations in catalog slice order.
    ///
    /// # Errors
    ///
    /// Returns an error if a catalog query fails or an operator kind is unsupported.
    pub(crate) fn load(
        connection: &mut PgConnection,
        objects: &mut CatalogObjects<'_>,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        use crate::schema::pg_catalog::pg_operator::pg_operator;

        let models = pg_operator::table
            .order(pg_operator::oid)
            .select(PgOperator::as_select())
            .load::<PgOperator>(connection)?;
        Self::from_models(models, objects)
    }

    /// Builds operator signatures and relations from `models`, ordered by
    /// OID, in that order.
    ///
    /// # Errors
    ///
    /// Returns an error if a namespace is missing or an operator kind is
    /// unsupported.
    pub(crate) fn from_models(
        mut models: Vec<PgOperator>,
        objects: &mut CatalogObjects<'_>,
    ) -> Result<Vec<Self>, diesel::result::Error> {
        // The catalog operator slice retains this OID order for positional links.
        (0..models.len())
            .map(|index| {
                let index_of = |oid| {
                    if oid == 0 {
                        None
                    } else {
                        models.binary_search_by_key(&oid, |model| model.oid).ok()
                    }
                };
                let commutator = index_of(models[index].oprcom);
                let negator = index_of(models[index].oprnegate);
                let model = &mut models[index];
                let kind = match model.oprkind.as_str() {
                    "b" => OperatorKind::Binary,
                    "l" => OperatorKind::Prefix,
                    kind => {
                        return Err(diesel::result::Error::DeserializationError(
                            format!("unsupported operator kind {kind}").into(),
                        ));
                    }
                };
                Ok(Self {
                    oid: model.oid,
                    target: CatalogIdentity {
                        schema: objects
                            .namespace(model.oprnamespace)
                            .ok_or(diesel::result::Error::NotFound)?,
                        name: std::mem::take(&mut model.oprname),
                    },
                    kind,
                    left: objects.type_identity(model.oprleft),
                    right: objects.type_identity(model.oprright),
                    result: objects.type_identity(model.oprresult),
                    implementation: objects.function(model.oprcode),
                    commutator,
                    negator,
                    can_hash: model.oprcanhash,
                    can_merge: model.oprcanmerge,
                    restriction_estimator: objects.function(model.oprrest),
                    join_estimator: objects.function(model.oprjoin),
                })
            })
            .collect()
    }
}

impl Metadata for PgOperatorEntry {
    type Meta = ();
}

impl OperatorLike for PgOperatorEntry {
    type DB = PgDieselDatabase;

    fn origin(&self, _database: &Self::DB) -> CatalogOrigin {
        if (1..16384).contains(&self.oid) && self.target.schema.as_ref() == "pg_catalog" {
            CatalogOrigin::Builtin
        } else {
            CatalogOrigin::Declared
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Catalog OIDs map directly to their original symbols"
    )]
    fn builtin_name(&self) -> Option<&str> {
        if self.target.schema.as_ref() != "pg_catalog" {
            return None;
        }
        // PostgreSQL 14–18 pg_operator.dat assigns these stable OIDs.
        Some(match self.oid {
            15 | 91 | 92 | 93 | 94 | 96 | 98 | 254 | 260 | 352 | 353 | 385 | 387 | 410 | 416
            | 503 | 532 | 533 | 607 | 620 | 649 | 670 | 792 | 900 | 974 | 1054 | 1070 | 1093
            | 1108 | 1120 | 1130 | 1201 | 1220 | 1320 | 1330 | 1500 | 1535 | 1550 | 1616 | 1752
            | 1784 | 1804 | 1862 | 1868 | 1955 | 2060 | 2347 | 2360 | 2373 | 2386 | 2536 | 2542
            | 2860 | 2972 | 2988 | 3222 | 3240 | 3362 | 3516 | 3629 | 3676 | 3882 | 5068 => "=",
            36 | 85 | 259 | 265 | 402 | 411 | 417 | 518 | 519 | 531 | 538 | 539 | 608 | 621
            | 630 | 643 | 644 | 671 | 713 | 901 | 1057 | 1071 | 1094 | 1109 | 1121 | 1131
            | 1202 | 1221 | 1321 | 1331 | 1501 | 1551 | 1586 | 1753 | 1785 | 1805 | 1863 | 1869
            | 1956 | 2061 | 2350 | 2363 | 2376 | 2389 | 2539 | 2545 | 2861 | 2973 | 2989 | 3223
            | 3241 | 3315 | 3316 | 3363 | 3517 | 3630 | 3677 | 3883 | 5072 => "<>",
            37 | 58 | 95 | 97 | 255 | 261 | 412 | 418 | 504 | 534 | 535 | 609 | 622 | 631 | 645
            | 660 | 664 | 672 | 793 | 902 | 1058 | 1072 | 1095 | 1110 | 1122 | 1132 | 1203
            | 1222 | 1322 | 1332 | 1502 | 1552 | 1587 | 1754 | 1786 | 1806 | 1864 | 1870 | 1957
            | 2062 | 2345 | 2358 | 2371 | 2384 | 2534 | 2540 | 2799 | 2862 | 2974 | 2990 | 3224
            | 3242 | 3364 | 3518 | 3627 | 3674 | 3884 | 5073 => "<",
            59 | 76 | 258 | 264 | 413 | 419 | 502 | 520 | 521 | 536 | 537 | 610 | 623 | 633
            | 646 | 662 | 666 | 674 | 794 | 903 | 1060 | 1073 | 1097 | 1112 | 1123 | 1133
            | 1205 | 1224 | 1324 | 1334 | 1503 | 1554 | 1589 | 1756 | 1787 | 1807 | 1865 | 1871
            | 1959 | 2064 | 2349 | 2362 | 2375 | 2388 | 2538 | 2544 | 2800 | 2865 | 2975 | 2991
            | 3225 | 3243 | 3366 | 3519 | 3632 | 3679 | 3887 | 5074 => ">",
            80 | 256 | 262 | 414 | 420 | 505 | 522 | 523 | 540 | 541 | 611 | 624 | 632 | 647
            | 661 | 665 | 673 | 795 | 904 | 1059 | 1074 | 1096 | 1111 | 1124 | 1134 | 1204
            | 1223 | 1323 | 1333 | 1504 | 1553 | 1588 | 1694 | 1755 | 1788 | 1808 | 1866 | 1872
            | 1958 | 2063 | 2346 | 2359 | 2372 | 2385 | 2535 | 2541 | 2801 | 2863 | 2976 | 2992
            | 3226 | 3244 | 3365 | 3520 | 3628 | 3675 | 3885 | 5075 => "<=",
            82 | 257 | 263 | 415 | 430 | 501 | 524 | 525 | 542 | 543 | 612 | 625 | 634 | 648
            | 663 | 667 | 675 | 796 | 905 | 1061 | 1075 | 1098 | 1113 | 1125 | 1135 | 1206
            | 1225 | 1325 | 1335 | 1505 | 1555 | 1590 | 1695 | 1757 | 1789 | 1809 | 1867 | 1873
            | 1960 | 2065 | 2348 | 2361 | 2374 | 2387 | 2537 | 2543 | 2802 | 2864 | 2977 | 2993
            | 3227 | 3245 | 3367 | 3521 | 3631 | 3678 | 3886 | 5076 => ">=",
            349 | 374 | 375 | 654 | 1797 | 2018 | 2779 | 2780 | 3284 | 3633 | 3681 => "||",
            433 | 490 | 498 | 755 | 757 | 759 | 968 | 1511 | 2751 | 2869 | 2870 | 2871 | 3246
            | 3693 | 3889 | 3890 | 4539 => "@>",
            439 | 529 | 530 | 1762 => "%",
            473 | 590 | 595 | 682 | 773 | 1763 => "@",
            484 | 554 | 555 | 556 | 557 | 558 | 559 | 584 | 585 | 587 | 592 | 685 | 689 | 693
            | 732 | 737 | 805 | 819 | 823 | 907 | 967 | 1077 | 1099 | 1101 | 1117 | 1127 | 1328
            | 1329 | 1336 | 1338 | 1399 | 1517 | 1751 | 1759 | 1801 | 1803 | 2067 | 2068 | 2639
            | 2640 | 3228 | 3285 | 3286 | 3398 | 3899 | 4393 | 5027 => "-",
            485 | 493 | 507 | 931 | 1506 | 1795 | 1878 | 1884 | 1890 | 3893 | 4395 | 4396
            | 4397 => "<<",
            486 | 494 | 1507 | 2875 | 2876 | 2877 | 3895 => "&<",
            487 | 495 | 1508 | 3585 | 3896 | 4035 | 4142 => "&>",
            488 | 496 | 508 | 933 | 1509 | 1796 | 1879 | 1885 | 1891 | 3894 | 4398 | 4399
            | 4400 => ">>",
            489 | 497 | 511 | 512 | 756 | 758 | 1510 | 1546 | 1547 | 1548 | 1549 | 2752 | 2872
            | 2873 | 2874 | 3250 | 3694 | 3891 | 3892 | 4540 => "<@",
            491 | 499 | 510 | 1512 => "~=",
            492 | 500 | 1513 | 2750 | 2866 | 2867 | 2868 | 3552 | 3680 | 3888 => "&&",
            506 | 800 => ">^",
            509 | 801 => "<^",
            513 | 969 | 970 | 971 | 1420 | 3636 | 3637 | 3762 | 3763 | 4013 => "@@",
            514 | 526 | 544 | 545 | 589 | 594 | 686 | 690 | 694 | 733 | 738 | 806 | 820 | 824
            | 843 | 845 | 908 | 912 | 914 | 916 | 917 | 918 | 1119 | 1129 | 1518 | 1583 | 1584
            | 1760 | 3346 | 3349 | 3900 | 4394 => "*",
            517 | 606 | 613 | 614 | 615 | 616 | 617 | 618 | 706 | 707 | 708 | 709 | 712 | 760
            | 761 | 762 | 763 | 784 | 1382 | 1383 | 1520 | 1522 | 1523 | 1524 | 3276 | 3289
            | 3291 | 5005 => "<->",
            527 | 528 | 546 | 547 | 588 | 593 | 687 | 691 | 695 | 734 | 739 | 807 | 821 | 825
            | 844 | 909 | 913 | 915 | 1118 | 1128 | 1519 | 1585 | 1761 | 3347 | 3825 => "/",
            550 | 551 | 552 | 553 | 586 | 591 | 684 | 688 | 692 | 731 | 735 | 736 | 804 | 818
            | 822 | 906 | 966 | 1076 | 1100 | 1116 | 1126 | 1327 | 1337 | 1360 | 1361 | 1363
            | 1366 | 1516 | 1758 | 1800 | 1802 | 1849 | 1916 | 1917 | 1918 | 1919 | 1920 | 1921
            | 2066 | 2551 | 2552 | 2553 | 2554 | 2555 | 2637 | 2638 | 3898 | 4392 | 5025 | 5026 => {
                "+"
            }
            596 => "|/",
            597 => "||/",
            639 | 641 | 1055 | 1794 | 1877 | 1883 | 1889 | 2634 | 3147 | 3368 => "~",
            640 | 642 | 1056 => "!~",
            797 | 803 | 1521 | 1536 | 1617 | 1793 | 1876 | 1882 | 1888 => "#",
            798 | 802 | 1525 | 1537 | 1538 | 1539 | 1611 => "?#",
            799 | 1591 => "@-@",
            808 | 1528 | 1614 => "?-",
            809 | 1529 | 1615 | 3248 => "?|",
            932 => "<<=",
            934 => ">>=",
            965 | 1038 => "^",
            1207 | 1209 | 1211 | 2016 => "~~",
            1208 | 1210 | 1212 | 2017 => "!~~",
            1226 | 1228 | 1234 => "~*",
            1227 | 1229 | 1235 => "!~*",
            1514 | 2573 | 2577 | 4161 => "|>>",
            1515 | 2570 | 2574 | 4162 => "<<|",
            1526 | 1612 => "?||",
            1527 | 1613 => "?-|",
            1557 | 1558 | 1559 | 1566 | 1567 | 1568 | 1577 | 1578 => "##",
            1625 | 1627 | 1629 => "~~*",
            1626 | 1628 | 1630 => "!~~*",
            1791 | 1874 | 1880 | 1886 | 2635 | 3148 | 3369 => "&",
            1792 | 1875 | 1881 | 1887 | 2636 | 3149 | 3370 => "|",
            2314 | 2326 => "~<~",
            2315 | 2327 => "~<=~",
            2317 | 2329 => "~>=~",
            2318 | 2330 => "~>~",
            2571 | 2575 | 2589 => "&<|",
            2572 | 2576 | 2590 => "|&>",
            3188 => "*=",
            3189 => "*<>",
            3190 => "*<",
            3191 => "*>",
            3192 => "*<=",
            3193 => "*>=",
            3206 | 3967 => "#>>",
            3211 | 3212 | 3962 | 3964 => "->",
            3213 | 3966 => "#>",
            3247 => "?",
            3249 => "?&",
            3287 => "#-",
            3477 | 3481 | 3963 | 3965 => "->>",
            3660 | 3661 => "@@@",
            3682 => "!!",
            3877 => "^@",
            3897 | 4179 | 4180 | 4198 => "-|-",
            4012 => "@?",
            _ => return None,
        })
    }

    fn target_name(&self) -> TargetName<'_> {
        self.target.target()
    }

    fn kind(&self) -> OperatorKind {
        self.kind
    }

    fn left_type<'db>(&'db self, _database: &'db Self::DB) -> Option<TargetName<'db>> {
        self.left.as_deref().map(CatalogIdentity::target)
    }

    fn right_type<'db>(&'db self, _database: &'db Self::DB) -> Option<TargetName<'db>> {
        self.right.as_deref().map(CatalogIdentity::target)
    }

    fn result_type<'db>(&'db self, _database: &'db Self::DB) -> Option<TargetName<'db>> {
        self.result.as_deref().map(CatalogIdentity::target)
    }

    fn implementation<'db>(&'db self, _database: &'db Self::DB) -> Option<&'db PgFunction> {
        self.implementation.as_deref()
    }

    fn commutator<'db>(&'db self, database: &'db Self::DB) -> Option<&'db Self> {
        database.operators()?.nth(self.commutator?)
    }

    fn negator<'db>(&'db self, database: &'db Self::DB) -> Option<&'db Self> {
        database.operators()?.nth(self.negator?)
    }

    fn can_hash(&self) -> bool {
        self.can_hash
    }

    fn can_merge(&self) -> bool {
        self.can_merge
    }

    fn restriction_estimator<'db>(&'db self, _database: &'db Self::DB) -> Option<&'db PgFunction> {
        self.restriction_estimator.as_deref()
    }

    fn join_estimator<'db>(&'db self, _database: &'db Self::DB) -> Option<&'db PgFunction> {
        self.join_estimator.as_deref()
    }
}
