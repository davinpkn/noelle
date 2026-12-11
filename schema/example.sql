-- Synthetic schema for the catalog slice of noelle.
--
-- Every object name here is neutral on purpose: the repository carries no
-- project, customer or production schema. The shape exercises identity
-- columns, primary/unique/foreign keys, defaults, an index, a view, a scalar
-- function and two procedures (one read that fills a temp table, one write).

CREATE TABLE dbo.category (
    category_id   int          IDENTITY(1,1) NOT NULL,
    category_code varchar(16)  NOT NULL,
    category_name varchar(64)  NOT NULL,
    CONSTRAINT pk_category PRIMARY KEY (category_id),
    CONSTRAINT uq_category_code UNIQUE (category_code)
)
GO

INSERT INTO dbo.category (category_code, category_name)
VALUES ('widgets', 'Widgets'), ('gadgets', 'Gadgets'), ('parts', 'Parts')
GO

CREATE TABLE dbo.widget (
    widget_id   int           IDENTITY(1,1) NOT NULL,
    widget_name varchar(64)   NOT NULL,
    category_id int           NOT NULL,
    price       decimal(10,2) NOT NULL DEFAULT (0),
    created_at  datetime      NOT NULL DEFAULT (getdate()),
    is_active   bit           NOT NULL DEFAULT (1),
    CONSTRAINT pk_widget PRIMARY KEY (widget_id),
    CONSTRAINT fk_widget_category FOREIGN KEY (category_id) REFERENCES dbo.category (category_id)
)
GO

CREATE TABLE dbo.gadget (
    gadget_id    int          IDENTITY(1,1) NOT NULL,
    widget_id    int          NOT NULL,
    gadget_label varchar(64)  NOT NULL DEFAULT ('gadget'),
    weight       decimal(8,3) NULL,
    CONSTRAINT pk_gadget PRIMARY KEY (gadget_id),
    CONSTRAINT fk_gadget_widget FOREIGN KEY (widget_id) REFERENCES dbo.widget (widget_id)
)
GO

CREATE TABLE dbo.gadget_part (
    part_id   int         IDENTITY(1,1) NOT NULL,
    gadget_id int         NOT NULL,
    part_name varchar(64) NOT NULL,
    CONSTRAINT pk_gadget_part PRIMARY KEY (part_id),
    CONSTRAINT fk_gadget_part_gadget FOREIGN KEY (gadget_id) REFERENCES dbo.gadget (gadget_id)
)
GO

CREATE TABLE dbo.shipment (
    shipment_id int          IDENTITY(1,1) NOT NULL,
    shipped_at  datetime     NOT NULL DEFAULT (getdate()),
    destination varchar(128) NOT NULL,
    CONSTRAINT pk_shipment PRIMARY KEY (shipment_id)
)
GO

CREATE TABLE dbo.shipment_line (
    shipment_id int NOT NULL,
    line_no     int NOT NULL,
    widget_id   int NOT NULL,
    quantity    int NOT NULL DEFAULT (1),
    CONSTRAINT pk_shipment_line PRIMARY KEY (shipment_id, line_no),
    CONSTRAINT fk_shipment_line_shipment FOREIGN KEY (shipment_id) REFERENCES dbo.shipment (shipment_id),
    CONSTRAINT fk_shipment_line_widget FOREIGN KEY (widget_id) REFERENCES dbo.widget (widget_id)
)
GO

CREATE INDEX ix_widget_name ON dbo.widget (widget_name)
GO

CREATE VIEW dbo.widget_catalog AS
SELECT widget_id, widget_name, category_id, price
FROM dbo.widget
GO

CREATE FUNCTION dbo.gadget_label(@gadget_id int)
RETURNS varchar(64)
AS
BEGIN
    RETURN 'gadget-' + CAST(@gadget_id AS varchar(12))
END
GO

CREATE PROCEDURE dbo.list_widgets
AS
BEGIN
    SET NOCOUNT ON
    SELECT widget_id, widget_name INTO #widget_list FROM dbo.widget
    SELECT widget_id, widget_name FROM #widget_list
END
GO

CREATE PROCEDURE dbo.add_widget
    @widget_name varchar(64),
    @category_id int
AS
BEGIN
    SET NOCOUNT ON
    INSERT INTO dbo.widget (widget_name, category_id) VALUES (@widget_name, @category_id)
    RETURN 0
END
GO
