-- Synthetic acceptance profile with neutral object names and sample data.

CREATE TABLE dbo.acceptance_category (
    category_id   int         IDENTITY(1,1) NOT NULL,
    category_code varchar(16) NOT NULL,
    CONSTRAINT pk_acceptance_category PRIMARY KEY (category_id)
)
GO

CREATE TABLE dbo.acceptance_item (
    item_id     int         IDENTITY(1,1) NOT NULL,
    category_id int         NOT NULL,
    item_name   varchar(32) NOT NULL,
    quantity    int         NOT NULL,
    CONSTRAINT pk_acceptance_item PRIMARY KEY (item_id),
    CONSTRAINT fk_acceptance_item_category FOREIGN KEY (category_id)
        REFERENCES dbo.acceptance_category (category_id)
)
GO

INSERT INTO dbo.acceptance_category (category_code) VALUES ('a'), ('b')
GO

INSERT INTO dbo.acceptance_item (category_id, item_name, quantity)
VALUES (1, 'alpha', 2), (1, 'beta', 3), (2, 'gamma', 5)
GO

CREATE PROCEDURE dbo.acceptance_bump
    @quantity int
AS
BEGIN
    INSERT INTO dbo.acceptance_item (category_id, item_name, quantity)
    VALUES (1, 'bump', @quantity)
    SELECT SUM(quantity) AS sequence FROM dbo.acceptance_item
END
GO
